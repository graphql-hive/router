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
use crate::query_planner::planner::cond::{self, Atom};
use crate::query_planner::planner::lex::FxMap;
use crate::query_planner::planner::op::{Op, Sel, Span};
use crate::query_planner::planner::plan::{req_alias, typed_alias, Plan, SelectionKind};
use crate::query_planner::planner::print::{KeyStep, Request as Printed};
use crate::query_planner::planner::schema::{KeySel, Schema, TypeId, LIST_SHIFT, NONE};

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
    pub layouts: Vec<ObjectLayout>,
    /// For an object field: the layout per concrete type of its value
    pub children: Vec<Children>,
    pub root_layout: u32,
    pub root_ty: TypeId,
    /// The operation's variables, by id
    pub vars: Vec<Var>,
    /// Conditions as all-of atoms (variable id, wanted value); 0 always holds
    pub conds: Vec<Box<[(u16, bool)]>>,
    /// Enum values, by `FieldLayout::child` of an enum leaf
    pub enums: Vec<Box<[Box<[u8]>]>>,
    pub mutation: bool,
    pub root_type: Box<str>,
    /// Type names a step keeps (an abstract type's objects, or one object type)
    pub type_sets: Vec<Box<[Box<[u8]>]>>,
    /// Type sets of `FieldLayout::type_guard`, sorted
    pub guards: Vec<Box<[TypeId]>>,
    /// Size of the last client response, to size the next one's buffer
    pub output_hint: std::sync::atomic::AtomicU32,
    /// The `@defer` fragments, parents before their children. Empty without `@defer`.
    pub blocks: Vec<DeferBlock>,
    /// Per condition, the innermost block among its atoms (`NONE` for none). Empty without
    /// `@defer`.
    pub cond_block: Vec<u32>,
    /// (request, block): the requests a block's part waits for. A request in no pair is the
    /// primary part's.
    pub block_requests: Box<[(u32, u32)]>,
    /// Where the names of the written fields authorization or a plugin's filter took out
    /// start in the planned text, sorted. The actual cost leaves them out.
    pub masked: Box<[u32]>,
}

/// Condition atoms from this variable id up are `@defer` blocks (`id - DEFER_ATOM`): the
/// block's fields hold in the primary part only when the block isn't deferred
pub const DEFER_ATOM: u16 = 0x8000;

/// A spread's id among `@defer` fragments, next to inline fragment ids (same as the planner's)
pub const SPREAD: u32 = 1 << 29;

/// A `@defer` fragment where it's written: the same fragment under another block is another
/// block
pub struct DeferBlock {
    /// The block it's nested in, `NONE` for the primary part
    pub parent: u32,
    /// The inline fragment, or the spread with `SPREAD`
    pub frag: u32,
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

pub struct Var {
    pub name: Box<str>,
    /// `$name` with quotes, as a JSON key: `"name":`
    pub json_key: Box<[u8]>,
    /// The default when it's a literal boolean, for conditions
    pub default_bool: Option<bool>,
    /// One the router works out (`SelectionKind::NoneOf`): true unless all of these (variable id,
    /// wanted value) hold. The client doesn't send it.
    pub none_of: Option<Box<[(u16, bool)]>>,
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
    /// The class of objects under it, `NO_CLASS` for a leaf
    pub child: u32,
    /// Its cell: its own position, or for a field the planner aliased per type (`key__Type`)
    /// the cell of the key it stands for
    pub cell: u16,
}

impl Key {
    fn new(name: &str, child: u32, cell: usize) -> Key {
        let mut quoted = Vec::with_capacity(name.len() + 2);
        quoted.push(b'"');
        quoted.extend_from_slice(name.as_bytes());
        quoted.push(b'"');
        let mut prefix = [0u8; 8];
        let n = quoted.len().min(8);
        prefix[..n].copy_from_slice(&quoted[..n]);
        let mut key_colon = 0u128;
        if quoted.len() < 16 {
            let mut kc = [0u8; 16];
            kc[..quoted.len()].copy_from_slice(&quoted);
            kc[quoted.len()] = b':';
            key_colon = u128::from_le_bytes(kc);
        }
        Key {
            quoted: quoted.len() as u16,
            quoted_key: quoted.into(),
            prefix: u64::from_le_bytes(prefix),
            key_colon,
            child,
            cell: cell as u16,
        }
    }

    /// Response keys are GraphQL names: the quotes are all there is to strip
    pub fn name(&self) -> &str {
        std::str::from_utf8(&self.quoted_key[1..self.quoted_key.len() - 1]).unwrap_or_default()
    }

    pub fn index_in(keys: &[Key], name: &str) -> u16 {
        // bytes, not `name()`: no UTF-8 check per key compared
        let name = name.as_bytes();
        keys.iter()
            .position(|k| &k.quoted_key[1..k.quoted_key.len() - 1] == name)
            .map_or(NO_FIELD, |i| i as u16)
    }
}

/// Any of these conditions (ids into `ExecutionProgram::conds`); `None` always.
pub type RunConditions = Option<Box<[u32]>>;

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

/// (quoted type name, request head, the variables it declares), see `CtxReq::by_type`
pub type TypeSplit = (Box<[u8]>, Box<[u8]>, Box<[u16]>);

/// Most waves of @fromContext groups one request carries.
/// ponytail: a fixed cap so `CtxReq::class` is static; more waves go in more requests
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
        for w in 0..n {
            if !s.ends_with('(') {
                s.push(',');
            }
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

fn push_wave(s: &mut String, tpl: &str, w: usize) {
    let mut parts = tpl.split('\u{1}');
    s.push_str(parts.next().unwrap_or(""));
    for part in parts {
        s.push_str(&w.to_string());
        s.push_str(part);
    }
}

/// The copied parts of `text`, an entity request (`query(<defs>){<fields>}<fragments>`):
/// (shared definitions, copied ones, fields, fragments). `grouped` are the variables each copy
/// gets its own of. `None` when the text isn't of that shape.
fn ctx_template(text: &str, grouped: &[String]) -> Option<(String, String, String, String)> {
    let rest = text.strip_prefix("query(")?;
    let close = matching(rest, b'(', b')')?;
    let (defs, rest) = (&rest[..close], rest[close + 1..].strip_prefix('{')?);
    let close = matching(rest, b'{', b'}')?;
    let (fields, frags) = (&rest[..close], &rest[close + 1..]);
    let frag_names: Vec<&str> = frags
        .match_indices("fragment ")
        .map(|(i, _)| {
            let s = &frags[i + 9..];
            &s[..s
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(s.len())]
        })
        .collect();
    let (mut shared, mut copied) = (Vec::new(), Vec::new());
    for def in split_top(defs, b',') {
        let name = def.strip_prefix('$')?.split(':').next()?;
        if grouped.iter().any(|g| g == name) {
            copied.push(format!("${name}_\u{1}{}", &def[1 + name.len()..]));
        } else {
            shared.push(def.to_string());
        }
    }
    let mut out_fields = Vec::new();
    for field in split_top(fields, b' ') {
        // `_e3:_entities(...)` or `_entities(...)`
        let (key, call) = match field.split_once(':') {
            Some((k, c)) if !k.contains('(') => (k, c),
            _ => ("_entities", field),
        };
        out_fields.push(format!(
            "{key}_\u{1}:{}",
            wave_names(call, grouped, &frag_names)
        ));
    }
    Some((
        shared.join(","),
        copied.join(","),
        out_fields.join(" "),
        wave_names(frags, grouped, &frag_names),
    ))
}

/// `text`, an entity request, without the `... on T` parts for the types of `all` other
/// than `name` (quoted) and without definitions of the variables that leaves unused.
fn only_types(text: &str, name: &[u8], all: &[&[u8]]) -> Option<String> {
    const CALL: &str = "_entities(representations:$representations){";
    let at = text.find(CALL)? + CALL.len();
    let close = at + matching(&text[at..], b'{', b'}')?;
    let quoted = |t: &str| format!("\"{t}\"");
    // `...on T{…}` has a space at the top: put the pieces back together
    let inner = &text[at..close];
    let mut items: Vec<&str> = Vec::new();
    let mut glue = false;
    for piece in split_top(inner, b' ') {
        match items.last_mut() {
            Some(last) if glue => {
                let start = last.as_ptr() as usize - inner.as_ptr() as usize;
                let end = piece.as_ptr() as usize - inner.as_ptr() as usize + piece.len();
                *last = &inner[start..end];
            }
            _ => items.push(piece),
        }
        glue = piece == "...on";
    }
    let kept: Vec<&str> = items
        .into_iter()
        .filter(|item| {
            let Some(rest) = item.strip_prefix("...on ") else {
                return true;
            };
            let ty = quoted(&rest[..rest.find(['{', ' ']).unwrap_or(rest.len())]);
            let ty = ty.as_bytes();
            name == ty || !all.contains(&ty)
        })
        .collect();
    let body = format!("{}{}{}", &text[..at], kept.join(" "), &text[close..]);
    // drop definitions of what's no longer used
    let rest = body.strip_prefix("query(")?;
    let end = matching(rest, b'(', b')')?;
    let after = &rest[end + 1..];
    let defs: Vec<&str> = split_top(&rest[..end], b',')
        .into_iter()
        .filter(|d| {
            let n = d.trim_start_matches('$').split(':').next().unwrap_or("");
            uses_var(after, n)
        })
        .collect();
    Some(if defs.is_empty() {
        format!("query{after}")
    } else {
        format!("query({}){after}", defs.join(","))
    })
}

/// Whether `text` has `$name` (the whole name)
fn uses_var(text: &str, name: &str) -> bool {
    let pat = format!("${name}");
    text.match_indices(&pat).any(|(i, _)| {
        !text[i + pat.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Where the bracket opened before `s` closes (strings skipped)
pub(crate) fn matching(s: &str, open: u8, close: u8) -> Option<usize> {
    let b = s.as_bytes();
    let (mut depth, mut i) = (0usize, 0);
    while i < b.len() {
        match b[i] {
            b'"' => i = skip_string(b, i),
            c if c == open => depth += 1,
            c if c == close => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The index of the closing quote of the string starting at `i` (block strings too)
pub(crate) fn skip_string(b: &[u8], i: usize) -> usize {
    if b[i..].starts_with(b"\"\"\"") {
        let mut j = i + 3;
        while j < b.len() && !b[j..].starts_with(b"\"\"\"") {
            j += if b[j] == b'\\' { 2 } else { 1 };
        }
        return (j + 2).min(b.len());
    }
    let mut j = i + 1;
    while j < b.len() && b[j] != b'"' {
        j += if b[j] == b'\\' { 2 } else { 1 };
    }
    j
}

/// `s` split at `sep` outside brackets and strings
fn split_top(s: &str, sep: u8) -> Vec<&str> {
    let b = s.as_bytes();
    let (mut out, mut depth, mut start, mut i) = (Vec::new(), 0i32, 0, 0);
    while i < b.len() {
        match b[i] {
            b'"' => i = skip_string(b, i),
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => depth -= 1,
            c if c == sep && depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// `s` with each `$v` of `grouped` and each fragment of `frags` (spread or defined) given
/// the wave mark
fn wave_names(s: &str, grouped: &[String], frags: &[&str]) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len() + 16);
    let (mut i, mut copied) = (0, 0);
    let name_at = |j: usize| {
        let end = s[j..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(s.len(), |e| j + e);
        (&s[j..end], end)
    };
    while i < b.len() {
        let mark = match b[i] {
            b'"' => {
                i = skip_string(b, i) + 1;
                continue;
            }
            b'$' => {
                let (n, end) = name_at(i + 1);
                grouped.iter().any(|g| g == n).then_some(end)
            }
            b'.' if s[i..].starts_with("...") => {
                let (n, end) = name_at(i + 3);
                frags.contains(&n).then_some(end)
            }
            b'f' if s[i..].starts_with("fragment ") && (i == 0 || b[i - 1] == b' ') => {
                let (n, end) = name_at(i + 9);
                frags.contains(&n).then_some(end)
            }
            _ => None,
        };
        match mark {
            Some(end) => {
                out.push_str(&s[copied..end]);
                out.push_str("_\u{1}");
                copied = end;
                i = end;
            }
            None => i += 1,
        }
    }
    out.push_str(&s[copied..]);
    out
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

/// `... on T` fields in a key: the types and their fields
pub type OnType = (Box<[TypeId]>, Box<[RepresentationField]>);

#[derive(Clone)]
pub struct RepresentationField {
    /// `"name":`, as written into the representation
    pub json_key: Box<[u8]>,
    /// Its cell in the object read
    pub field: u16,
    /// More cells it may be in, read when `field` is missing: where the planner aliased it
    /// per type (`Plan::apart_tags`)
    pub fallback_cells: Box<[u16]>,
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

pub fn build(s: &Schema, p: &Plan, requests: &[Printed]) -> ExecutionProgram {
    let opts = CompileOptions {
        defer: true,
        ..Default::default()
    };
    build_for(s, p, requests, opts)
}

/// `build`, with entity aliases copying entities the response already has
/// (`traffic_shaping.entity_reuse`)
pub fn build_with_reuse(s: &Schema, p: &Plan, requests: &[Printed]) -> ExecutionProgram {
    let opts = CompileOptions {
        entity_reuse: true,
        defer: true,
        ..Default::default()
    };
    build_for(s, p, requests, opts)
}

pub fn build_for(
    s: &Schema,
    p: &Plan,
    requests: &[Printed],
    opts: CompileOptions,
) -> ExecutionProgram {
    build_inner(s, p, requests, opts).0
}

/// `build_with_reuse` without `@defer`, plus the reuse each alias got as response paths, for
/// showing it in a plan (the node addon)
pub fn build_described(
    s: &Schema,
    p: &Plan,
    requests: &[Printed],
) -> (ExecutionProgram, Vec<DescribedReuse>) {
    let opts = CompileOptions {
        entity_reuse: true,
        defer: false,
        describe_reuse: true,
    };
    build_inner(s, p, requests, opts)
}

/// A step of a reuse source: response key, type condition, how many lists deep the field is
pub type SourceStep = (Box<str>, Option<Box<str>>, u8);

/// An alias's `Reuse` in response terms
pub struct DescribedReuse {
    pub request: u32,
    pub alias: u32,
    /// The entity type the copied fields are on
    pub ty: Box<str>,
    /// Per source, its steps
    pub sources: Vec<Vec<SourceStep>>,
    /// (response key, field name) of each copied field
    pub copy: Vec<(Box<str>, Box<str>)>,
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
    // each fetch's keys as its alias printed them, fetches in plan order
    let mut printed = vec![FetchAt::default(); p.fetches.len()];
    for (ri, r) in requests.iter().enumerate() {
        for (ai, a) in r.aliases.iter().enumerate() {
            for &f in &a.fetches {
                printed[f as usize] = FetchAt {
                    request: ri as u32,
                    alias: ai as u32,
                };
            }
        }
    }
    for (f, at) in printed.iter().enumerate() {
        let r = &requests[at.request as usize];
        b.fetch_keys(f as u32, &r.aliases[at.alias as usize].keys, &r.pieces);
    }
    b.finish_classes();
    let reqs = b.requests(requests, &printed, &entity_classes);
    let root_type = p.root_ty();
    let root_class = b.final_class(0);
    let root_layout = b.layout(b.root_group, root_class, root_type);
    let described = std::mem::take(&mut b.described);
    b.put_back();
    let cond_block = if b.blocks.is_empty() {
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
    let program = ExecutionProgram {
        masked: Box::default(),
        guesses,
        widths: classes.iter().map(|c| c.keys.len() as u16).collect(),
        classes,
        root_class,
        requests: reqs,
        layouts: b.layouts,
        children: b.children,
        root_layout,
        root_ty: root_type,
        vars: b.vars,
        conds: b.conds,
        enums: b.enums,
        mutation: p.op.mutation,
        root_type: s.type_name(root_type).into(),
        type_sets: std::mem::take(&mut b.type_sets),
        guards: std::mem::take(&mut b.guards),
        output_hint: Default::default(),
        cond_block,
        block_requests: block_requests(p, requests, &b.blocks),
        blocks: std::mem::take(&mut b.blocks),
    };
    (program, described)
}

/// Which blocks each deferred request is for. The planner defers fewer fragments than are
/// written (none at the root, say), so a planned block goes to every block of its fragment
/// under a match of its parent.
fn block_requests(p: &Plan, requests: &[Printed], blocks: &[DeferBlock]) -> Box<[(u32, u32)]> {
    fn matches(p: &Plan, blocks: &[DeferBlock], b: u32, d: u32) -> bool {
        let planned = &p.defers[d as usize];
        if blocks[b as usize].frag != planned.inline {
            return false;
        }
        if planned.parent == NONE {
            return true;
        }
        let mut a = blocks[b as usize].parent;
        while a != NONE {
            if matches(p, blocks, a, planned.parent) {
                return true;
            }
            a = blocks[a as usize].parent;
        }
        false
    }
    let mut out = Vec::new();
    for (i, r) in requests.iter().enumerate() {
        if r.defer == NONE {
            continue;
        }
        for b in 0..blocks.len() as u32 {
            if matches(p, blocks, b, r.defer) && !out.contains(&(i as u32, b)) {
                out.push((i as u32, b));
            }
        }
    }
    out.into()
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
    /// own-path slots only: the parent fetch's position at the same path (`NONE`: none),
    /// once asked
    parent_at: Option<u32>,
}

impl<'a> Positions<'a> {
    /// The response path to position `i`: the fetch's path, then each position down to it
    fn path(&self, mut i: usize) -> Box<[(&'a str, TypeId)]> {
        let mut path = Vec::new();
        while i != NONE as usize {
            path.push(self.at[i].seg);
            i = self.at[i].parent as usize;
        }
        path.extend(self.segs.iter().rev());
        path.reverse();
        path.into()
    }

    /// `path`'s list depths
    fn lists(&self, mut i: usize) -> Vec<u8> {
        let mut lists = Vec::new();
        while i != NONE as usize {
            lists.push(self.at[i].list);
            i = self.at[i].parent as usize;
        }
        lists.extend(self.seg_lists.iter().rev());
        lists.reverse();
        lists
    }

    /// Whether position `i` here and `j` in `b` sit at the same response path, without
    /// building either
    fn same_path(a: &Self, mut i: usize, b: &Self, mut j: usize) -> bool {
        while i != NONE as usize && j != NONE as usize {
            if a.at[i].seg != b.at[j].seg {
                return false;
            }
            i = a.at[i].parent as usize;
            j = b.at[j].parent as usize;
        }
        // what's left of either side, then the fetch paths, must line up
        let rest = |p: &Self, mut i: usize| {
            let mut v = Vec::new();
            while i != NONE as usize {
                v.push(p.at[i].seg);
                i = p.at[i].parent as usize;
            }
            v.extend(p.segs.iter().rev());
            v
        };
        rest(a, i) == rest(b, j)
    }
}

macro_rules! scratch {
    ($($f:ident: $t:ty),* $(,)?; keep $($k:ident: $kt:ty),* $(,)?) => {
        /// The builder's own containers (none of them ends up in the program), kept per thread
        /// between builds so a build doesn't allocate them again
        #[derive(Default)]
        struct Scratch {
            $($f: $t,)*
            $($k: $kt,)*
        }

        impl Builder<'_, '_, '_> {
            /// hands the scratch containers back, empty, for the next build on this thread
            fn put_back(&mut self) {
                let mut sc = Scratch {
                    $($f: std::mem::take(&mut self.$f),)*
                    $($k: std::mem::take(&mut self.$k),)*
                };
                $(sc.$f.clear();)*
                SCRATCH.set(Some(Box::new(sc)));
            }
        }
    };
}

scratch! {
    classes: Vec<StoreClassBuilder>,
    set_lists: FxMap<Vec<u32>, u32>,
    path_class: Vec<u32>,
    walked: FxMap<(u32, u32), ()>,
    final_ids: Vec<u32>,
    cond_ids: FxMap<Vec<(u16, bool)>, u32>,
    groups: FxMap<Vec<(u32, u32)>, u32>,
    group_list: Vec<Vec<(u32, u32)>>,
    canon_sets: Vec<u32>,
    canon_ids: FxMap<u32, u32>,
    layout_ids: FxMap<(u32, u32, TypeId), u32>,
    guard_ids: FxMap<Box<[TypeId]>, u32>,
    narrowed: FxMap<(TypeId, u32, TypeId), Option<u32>>,
    masks: Vec<u64>,
    children_ids: FxMap<(u32, u32, TypeId), u32>,
    cond_types: FxMap<u32, TypeId>,
    key_slot: Vec<u32>,
    enum_ids: FxMap<TypeId, u32>,
    type_set_ids: FxMap<TypeId, u32>,
    path_steps: Vec<Option<(Step, u32)>>,
    class_kids: Vec<Box<[(u32, u16)]>>,
    named: Vec<u32>,
    chain: Vec<u32>,
    key_stack: Vec<u32>;
    keep
    layout_bufs: Vec<Box<LayoutBufs>>,
}

thread_local! {
    // keeps the biggest build's capacity per thread: memory traded for build time
    static SCRATCH: std::cell::Cell<Option<Box<Scratch>>> = const { std::cell::Cell::new(None) };
}

struct StoreClassBuilder {
    /// union-find parent (itself for a root)
    parent: u32,
    /// (key, child class or NO_CLASS), in the order seen
    children_by_key: Vec<(u32, u32)>,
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
    classes: Vec<StoreClassBuilder>,
    set_lists: FxMap<Vec<u32>, u32>,
    /// class of each path node, NO_CLASS until asked
    path_class: Vec<u32>,
    walked: FxMap<(u32, u32), ()>,
    /// final class id of each root class
    final_ids: Vec<u32>,
    pub(crate) classes_out: Vec<StoreClass>,
    vars: Vec<Var>,
    conds: Vec<Box<[(u16, bool)]>>,
    cond_ids: FxMap<Vec<(u16, bool)>, u32>,
    pub(crate) groups: FxMap<Vec<(u32, u32)>, u32>,
    pub(crate) group_list: Vec<Vec<(u32, u32)>>,
    /// per selection set, the first set written the same way (`canon`)
    pub(crate) canon_sets: Vec<u32>,
    pub(crate) canon_ids: FxMap<u32, u32>,
    root_group: u32,
    pub(crate) layouts: Vec<ObjectLayout>,
    /// layouts by (group, class, field type): one per place in the response, shared by every
    /// concrete type there
    pub(crate) layout_ids: FxMap<(u32, u32, TypeId), u32>,
    /// the field type of the layout being built
    pub(crate) pos_ret: TypeId,
    /// type sets entries are kept to (`FieldLayout::type_guard`), 0 for none
    pub(crate) guards: Vec<Box<[TypeId]>>,
    pub(crate) guard_ids: FxMap<Box<[TypeId]>, u32>,
    /// the object types of the layout being built
    pub(crate) pos_types: &'a [TypeId],
    /// `narrow`'s answers by (field type, type set, type condition)
    pub(crate) narrowed: FxMap<(TypeId, u32, TypeId), Option<u32>>,
    /// Some escaped field is asked for only on some object types (`Plan::unit_objs`): reps
    /// may need splitting per object type
    objs_narrowed: bool,
    pub(crate) masks: Vec<u64>,
    /// child lists by (group, class, field type)
    pub(crate) children_ids: FxMap<(u32, u32, TypeId), u32>,
    /// type of each type condition, by where it starts in the text
    pub(crate) cond_types: FxMap<u32, TypeId>,
    /// per key id, a scratch index while one class groups its keys, else u32::MAX
    key_slot: Vec<u32>,
    /// boxed: taking one and putting it back moves a pointer, not seven vectors
    #[allow(clippy::vec_box)]
    pub(crate) layout_bufs: Vec<Box<LayoutBufs>>,
    pub(crate) children: Vec<Children>,
    pub(crate) enums: Vec<Box<[Box<[u8]>]>>,
    pub(crate) enum_ids: FxMap<TypeId, u32>,
    type_sets: Vec<Box<[Box<[u8]>]>>,
    type_set_ids: FxMap<TypeId, u32>,
    reuse: bool,
    /// Record each alias's reuse in response terms too (`build_described`)
    describe: bool,
    described: Vec<DescribedReuse>,
    /// What `reuse` found last, for the caller to put in `described` with its alias
    last_described: Option<DescribedReuse>,
    /// per fetch, the object positions it fills (entity reuse), found when first asked
    positions: Vec<Option<Positions<'a>>>,
    /// per path node, its store step and the class under it, found once
    path_steps: Vec<Option<(Step, u32)>>,
    /// per final class, (key id, field) sorted by key id
    class_kids: Vec<Box<[(u32, u16)]>>,
    pub(crate) named: Vec<u32>,
    chain: Vec<u32>,
    /// `replay_keys`' class stack
    key_stack: Vec<u32>,
    /// The operation has `@defer` (then sets aren't shared by content, see `canon`)
    pub(crate) has_defer: bool,
    pub(crate) blocks: Vec<DeferBlock>,
    block_ids: FxMap<(u32, u32), u32>,
    /// The anchors `collect` found for the layout being built
    pub(crate) anchors: Vec<crate::executor::projection::plan::layout::DeferAnchor>,
}

impl<'a, 's, 'o> Builder<'a, 's, 'o> {
    fn new(s: &'a Schema<'s>, p: &'a Plan<'s, 'o>) -> Self {
        let op = p.op;
        let vars = op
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
                    name: name.into(),
                    json_key: format!("\"{name}\":").into_bytes().into(),
                    default_bool,
                    none_of: None,
                }
            })
            .collect::<Vec<_>>();
        // the router's own, right after: the printer numbers them so
        let mut vars = vars;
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
                name: name.into(),
                json_key: format!("\"{name}\":").into_bytes().into(),
                default_bool: None,
                none_of: Some(atoms.iter().map(|a| (id(a.var), a.want)).collect()),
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
            classes: sc.classes,
            set_lists: sc.set_lists,
            path_class: sc.path_class,
            walked: sc.walked,
            final_ids: sc.final_ids,
            classes_out: Vec::new(),
            vars,
            conds: vec![Box::new([])],
            cond_ids: sc.cond_ids,
            groups: sc.groups,
            group_list: sc.group_list,
            canon_sets: sc.canon_sets,
            canon_ids: sc.canon_ids,
            root_group: 0,
            layouts: Vec::new(),
            layout_ids: sc.layout_ids,
            pos_ret: NONE,
            guards: vec![Box::new([])],
            guard_ids: sc.guard_ids,
            pos_types: &[],
            narrowed: sc.narrowed,
            objs_narrowed: p.unit_objs.values().any(|o| !o.is_empty()),
            masks: sc.masks,
            children_ids: sc.children_ids,
            cond_types: sc.cond_types,
            key_slot: sc.key_slot,
            layout_bufs: sc.layout_bufs,
            children: Vec::new(),
            enums: Vec::new(),
            enum_ids: sc.enum_ids,
            type_sets: Vec::new(),
            type_set_ids: sc.type_set_ids,
            reuse: false,
            describe: false,
            described: Vec::new(),
            last_described: None,
            positions: Vec::new(),
            path_steps: sc.path_steps,
            class_kids: sc.class_kids,
            named: sc.named,
            chain: sc.chain,
            key_stack: sc.key_stack,
            has_defer: op.src.contains("@defer"),
            blocks: Vec::new(),
            block_ids: FxMap::default(),
            anchors: Vec::new(),
        };
        b.cond_ids.insert(Vec::new(), 0);
        // the op's keys first, so an op key id is its key id here too
        // borrowed: no copy of the names
        for &name in &op.keys.names {
            b.insert_key(std::borrow::Cow::Borrowed(name));
        }
        b.root_group = b.group(&[(op.root, 0)]);
        b
    }

    fn intern_key(&mut self, name: &str) -> u32 {
        if let Some(&k) = self.key_ids.get(name) {
            return k;
        }
        self.insert_key(std::borrow::Cow::Owned(name.to_string()))
    }

    fn insert_key(&mut self, name: std::borrow::Cow<'a, str>) -> u32 {
        let k = self.key_names.len() as u32;
        self.key_names.push(name.clone());
        self.key_ids.insert(name, k);
        k
    }

    // ---- store classes ----------------------------------------------------------------------

    fn new_class(&mut self) -> u32 {
        let id = self.classes.len() as u32;
        self.classes.push(StoreClassBuilder {
            parent: id,
            children_by_key: Vec::new(),
            aliases: Vec::new(),
        });
        id
    }

    fn find(&mut self, mut c: u32) -> u32 {
        while self.classes[c as usize].parent != c {
            let gp = self.classes[self.classes[c as usize].parent as usize].parent;
            self.classes[c as usize].parent = gp;
            c = gp;
        }
        c
    }

    /// One class for both, and for their children with the same key.
    fn union(&mut self, a: u32, b: u32) {
        let mut work = vec![(a, b)];
        while let Some((a, b)) = work.pop() {
            let (a, b) = (self.find(a), self.find(b));
            if a == b {
                continue;
            }
            self.classes[b as usize].parent = a;
            for x in std::mem::take(&mut self.classes[b as usize].aliases) {
                if !self.classes[a as usize].aliases.contains(&x) {
                    self.classes[a as usize].aliases.push(x);
                }
            }
            let kids = std::mem::take(&mut self.classes[b as usize].children_by_key);
            for (k, cb) in kids {
                match self.classes[a as usize]
                    .children_by_key
                    .iter()
                    .position(|&(ka, _)| ka == k)
                {
                    Some(i) => {
                        let ca = self.classes[a as usize].children_by_key[i].1;
                        match (ca == NO_CLASS, cb == NO_CLASS) {
                            (false, false) => work.push((ca, cb)),
                            (true, false) => self.classes[a as usize].children_by_key[i].1 = cb,
                            _ => {}
                        }
                    }
                    None => self.classes[a as usize].children_by_key.push((k, cb)),
                }
            }
        }
    }

    /// The child class of `c` at key `k`, made when there's none. `object`: the value is an
    /// object (a leaf kid becomes one).
    fn ensure_child_class(&mut self, c: u32, k: u32, is_object: bool) -> u32 {
        let c = self.find(c);
        if let Some(i) = self.classes[c as usize]
            .children_by_key
            .iter()
            .position(|&(ka, _)| ka == k)
        {
            let child = self.classes[c as usize].children_by_key[i].1;
            if child != NO_CLASS || !is_object {
                return child;
            }
            let n = self.new_class();
            self.classes[c as usize].children_by_key[i].1 = n;
            return n;
        }
        let child = if is_object {
            self.new_class()
        } else {
            NO_CLASS
        };
        self.classes[c as usize].children_by_key.push((k, child));
        child
    }

    /// Classes from the client's selections: the root class holds the root set, a key's child
    /// class every sub-selection of the fields with that key, fragments included.
    fn client_classes(&mut self) {
        let mut intro = Vec::new();
        self.collect_introspection_keys(self.op.root, &mut intro);
        let root = self.new_class();
        self.set_lists.insert(vec![self.op.root], root);
        let mut work = vec![(root, vec![self.op.root])];
        let mut flat: Vec<(u32, u32)> = Vec::new();
        while let Some((c, sets)) = work.pop() {
            flat.clear();
            for &set in &sets {
                self.flatten(set, &mut flat);
            }
            // key -> its child sets, in the order seen
            let mut groups: Vec<(u32, Vec<u32>)> = Vec::new();
            self.key_slot.resize(self.key_names.len(), u32::MAX);
            for &(k, child) in &flat {
                let slot = &mut self.key_slot[k as usize];
                if *slot == u32::MAX {
                    *slot = groups.len() as u32;
                    groups.push((k, Vec::new()));
                }
                let g = &mut groups[*slot as usize].1;
                if child != NONE && !g.contains(&child) {
                    g.push(child);
                }
            }
            for g in &groups {
                self.key_slot[g.0 as usize] = u32::MAX;
            }
            for (k, mut child_sets) in groups {
                // introspection is answered by the router as one value: kept whole, like a
                // custom scalar
                if child_sets.is_empty() || (c == root && intro.contains(&k)) {
                    self.classes[c as usize].children_by_key.push((k, NO_CLASS));
                    continue;
                }
                child_sets.sort_unstable();
                let child = match self.set_lists.get(&child_sets) {
                    Some(&id) => id,
                    None => {
                        let id = self.new_class();
                        self.set_lists.insert(child_sets.clone(), id);
                        work.push((id, child_sets));
                        id
                    }
                };
                self.classes[c as usize].children_by_key.push((k, child));
            }
        }
    }

    pub(crate) fn root_ty(&self) -> TypeId {
        self.p.root_ty()
    }

    /// The keys of the root's `__schema` and `__type` fields, fragments opened
    fn collect_introspection_keys(&self, set: u32, out: &mut Vec<u32>) {
        let op = self.op;
        for &sel in op.set(set) {
            match sel {
                Sel::Field(fid) => {
                    let f = &op.fields[fid as usize];
                    if is_introspection(op, fid) {
                        out.push(f.key);
                    }
                }
                Sel::Inline(i) => self.collect_introspection_keys(op.inlines[i as usize].set, out),
                Sel::Spread(sp) => {
                    let frag = op.spreads[sp as usize].frag;
                    self.collect_introspection_keys(op.frags[frag as usize].set, out)
                }
            }
        }
    }

    /// Every (key, sub-selection set) of `set`, fragments opened, type conditions ignored.
    fn flatten(&mut self, set: u32, out: &mut Vec<(u32, u32)>) {
        let op = self.op;
        for &sel in op.set(set) {
            match sel {
                Sel::Field(fid) => {
                    let f = &op.fields[fid as usize];
                    let k = f.key;
                    // sets written the same way share a class, like a fragment's
                    let child = if op.set(f.set).is_empty() {
                        NONE
                    } else {
                        self.canon(f.set)
                    };
                    out.push((k, child));
                }
                Sel::Inline(i) => self.flatten(op.inlines[i as usize].set, out),
                Sel::Spread(sp) => {
                    let frag = op.spreads[sp as usize].frag;
                    self.flatten(op.frags[frag as usize].set, out)
                }
            }
        }
    }

    fn path_class(&mut self, path: u32) -> u32 {
        if path == 0 {
            return self.find(0);
        }
        let known = self.path_class[path as usize];
        if known != NO_CLASS {
            return self.find(known);
        }
        let (parent, key, _, _) = self.p.paths.nodes[path as usize];
        let pc = self.path_class(parent);
        // past the op's keys: one the plan added
        let k = if key as usize >= self.op.keys.names.len() {
            self.intern_key(self.p.key_name(key))
        } else {
            key
        };
        let c = self.ensure_child_class(pc, k, true);
        self.path_class[path as usize] = c;
        c
    }

    /// Unions the classes of every path an alias is sent for. Returns per request, per alias,
    /// the class of its entities.
    fn request_classes(&mut self, requests: &[Printed]) -> Vec<Vec<u32>> {
        let mut out = Vec::with_capacity(requests.len());
        for r in requests {
            let mut per = Vec::new();
            if r.entity {
                for a in &r.aliases {
                    let mut class = NO_CLASS;
                    for &f in &a.fetches {
                        let c = self.path_class(self.p.fetches[f as usize].path);
                        if class == NO_CLASS {
                            class = c;
                        } else {
                            self.union(class, c);
                        }
                    }
                    per.push(class);
                }
            }
            out.push(per);
        }
        out
    }

    /// Adds the keys fetch `f` writes that the client didn't ask for (keys, `@requires` fields,
    /// `__typename`), from the steps its printed body left (`KeyStep`).
    fn fetch_keys(&mut self, f: u32, steps: &[KeyStep], pieces: &[(u32, Vec<KeyStep>)]) {
        let x = &self.p.fetches[f as usize];
        let class = if x.parent == NONE {
            self.find(0)
        } else {
            self.path_class(x.path)
        };
        self.replay_keys(steps, class, pieces);
    }

    fn replay_keys(&mut self, steps: &[KeyStep], class: u32, pieces: &[(u32, Vec<KeyStep>)]) {
        let mut stack = std::mem::take(&mut self.key_stack);
        let base = stack.len();
        let mut cur = self.find(class);
        for &step in steps {
            match step {
                KeyStep::Enter(n) => {
                    let k = self.node_key(n);
                    self.note_alias(cur, n, k);
                    let kid = self.ensure_child_class(cur, k, true);
                    stack.push(cur);
                    cur = self.find(kid);
                }
                KeyStep::Leaf(n) => {
                    let k = self.node_key(n);
                    self.note_alias(cur, n, k);
                    self.ensure_child_class(cur, k, false);
                }
                KeyStep::Exit => cur = stack.pop().unwrap_or(cur),
                KeyStep::Piece(root) => {
                    // a fragment once per class it's under
                    if self.walked.insert((root, cur), ()).is_some() {
                        continue;
                    }
                    if let Some((_, sub)) = pieces.iter().find(|p| p.0 == root) {
                        self.key_stack = stack;
                        self.replay_keys(sub, cur, pieces);
                        stack = std::mem::take(&mut self.key_stack);
                    }
                }
            }
        }
        stack.truncate(base);
        self.key_stack = stack;
    }

    /// A field the planner aliased per type comes back under `key__Type`: the reader puts it
    /// in the cell of `key`
    fn note_alias(&mut self, class: u32, n: u32, k: u32) {
        let SelectionKind::Typed(_, t) = self.p.nodes[n as usize].kind else {
            return;
        };
        let alias = self.intern_key(&typed_alias(
            &self.key_names[k as usize].clone(),
            self.s.type_name(t),
        ));
        let c = self.find(class);
        if !self.classes[c as usize].aliases.contains(&(k, alias)) {
            self.classes[c as usize].aliases.push((k, alias));
        }
    }

    /// The response key of a field node
    fn node_key(&mut self, n: u32) -> u32 {
        let (p, op, s) = (self.p, self.op, self.s);
        match p.nodes[n as usize].kind {
            SelectionKind::Field(fid) | SelectionKind::Typed(fid, _) => op.fields[fid as usize].key,
            SelectionKind::Added(nm) => self.intern_key(s.names.name(nm)),
            SelectionKind::Req(i) => {
                let (nm, args, tag) = &p.reqf[i as usize];
                self.intern_key(&req_alias(s.names.name(*nm), args, *tag))
            }
            _ => unreachable!("a key step on a node that isn't a field"),
        }
    }

    /// Gives every root class its final id and its keys their cells.
    fn finish_classes(&mut self) {
        let n = self.classes.len();
        self.final_ids = vec![NO_CLASS; n];
        let mut next = 0u32;
        for c in 0..n as u32 {
            if self.find(c) == c {
                self.final_ids[c as usize] = next;
                next += 1;
            }
        }
        let typename = self.intern_key("__typename");
        for c in 0..n as u32 {
            if self.find(c) != c {
                continue;
            }
            let kids = std::mem::take(&mut self.classes[c as usize].children_by_key);
            let mut keys = Vec::with_capacity(kids.len());
            let mut tn = NO_FIELD;
            for &(k, child) in &kids {
                if k == typename {
                    tn = keys.len() as u16;
                }
                let child = if child == NO_CLASS {
                    NO_CLASS
                } else {
                    self.final_class(child)
                };
                keys.push(Key::new(&self.key_names[k as usize], child, keys.len()));
            }
            // after every key of its own, so a key's position stays its cell
            for &(k, alias) in &self.classes[c as usize].aliases {
                let Some(at) = kids.iter().position(|x| x.0 == k) else {
                    continue;
                };
                let key = Key::new(&self.key_names[alias as usize], keys[at].child, at);
                keys.push(key);
            }
            let mut by_key: Vec<(u32, u16)> = kids
                .iter()
                .enumerate()
                .map(|(i, k)| (k.0, i as u16))
                .collect();
            by_key.sort_unstable();
            self.class_kids.push(by_key.into());
            self.classes[c as usize].children_by_key = kids;
            self.classes_out.push(StoreClass {
                keys: keys.into(),
                typename: tn,
                guesses: 0,
            });
        }
    }

    /// The root cells a root request's fields fill, found by their response keys
    fn root_cells(&mut self, r: &Printed) -> Box<[u16]> {
        let p = self.p;
        let class = self.final_class(0);
        let keys = &self.classes_out[class as usize].keys;
        let mut cells = Vec::new();
        let mut stack: Vec<u32> = r.aliases[0]
            .fetches
            .iter()
            .map(|&f| p.nodes[p.fetches[f as usize].root as usize].first_child)
            .collect();
        while let Some(n) = stack.pop() {
            if n == NONE {
                continue;
            }
            let node = &p.nodes[n as usize];
            stack.push(node.next_sibling);
            let SelectionKind::Field(fid) = node.kind else {
                // `@include` / `@skip` wrappers hold fields too
                stack.push(node.first_child);
                continue;
            };
            let key = p.op.keys.name(p.op.fields[fid as usize].key);
            let at = Key::index_in(keys, key);
            if at != NO_FIELD {
                cells.push(at);
            }
        }
        cells.into()
    }

    // ---- entity reuse -------------------------------------------------------------------------

    /// Where an alias can copy its entities from, among what the fetches in `from` put in the
    /// response. The fetches it copies from go in `used`. ponytail: leaf fields only, one
    /// representation type, no conditional selections on the way; anything else asks the
    /// subgraph as before.
    fn reuse(
        &mut self,
        fetches: &[u32],
        class: u32,
        reps: &[RepresentationTemplate],
        from: &[u32],
        earlier: &[u32],
        used: &mut Vec<u32>,
    ) -> Option<Box<Reuse>> {
        let (p, s) = (self.p, self.s);
        if reps.len() != 1 || (from.is_empty() && earlier.is_empty()) {
            return None;
        }
        let mut wanted: Vec<Leaf<'a>> = Vec::new();
        let mut nodes = Vec::new();
        for &f in fetches {
            nodes.clear();
            let first = p.nodes[p.fetches[f as usize].root as usize].first_child;
            self.children_through_on(first, true, &mut nodes)?;
            for &n in &nodes {
                let leaf = self.leaf(n, NONE, 0)?;
                if leaf.key != "__typename" && !wanted.iter().any(|w| w.key == leaf.key) {
                    wanted.push(leaf);
                }
            }
        }
        if wanted.is_empty() {
            return None;
        }
        let target_keys = &self.classes_out[class as usize].keys;
        let copy: Vec<u16> = wanted
            .iter()
            .map(|w| Key::index_in(target_keys, w.key))
            .collect();
        if copy.contains(&NO_FIELD) {
            return None;
        }
        // the representation's fields, by key: leaves only
        let fetch = &p.fetches[fetches[0] as usize];
        let rep = &fetch.reps[0];
        let flat = |sel: &KeySel| {
            sel.on.is_empty()
                && sel
                    .fields
                    .iter()
                    .all(|(_, sub)| sub.fields.is_empty() && sub.on.is_empty())
        };
        let key_sel = &s.ty(rep.ty).keys[rep.key as usize].sel;
        if !flat(key_sel) {
            return None;
        }
        let mut rep_keys: Vec<&str> = key_sel
            .fields
            .iter()
            .map(|(n, _)| s.names.name(*n))
            .collect();
        for q in &rep.requiring_fields {
            let sel = &s.requires[&(*q, fetch.sg)];
            if !flat(sel) {
                return None;
            }
            rep_keys.extend(sel.fields.iter().map(|(n, _)| s.names.name(*n)));
        }
        let types = &reps[0].types;
        // (fetch with the wanted fields, its position, fetch with the representation's fields
        // there); paths get built only for the ones that make it
        let mut found: Vec<(u32, usize, u32)> = Vec::new();
        // `earlier`: root fetches whole, and `n + f` for just the objects at entity fetch
        // `f`'s own path (the planner keeps apart only entity fetches a later one copies from)
        let n = p.fetches.len() as u32;
        let all = from.iter().copied();
        for slot in all.chain(earlier.iter().copied()) {
            self.positions_of(slot);
            let Some(len) = self.positions[slot as usize].as_ref().map(|x| x.at.len()) else {
                continue;
            };
            for i in 0..len {
                let at = &self.positions[slot as usize].as_ref().unwrap().at[i];
                if !types.iter().all(|t| at.possible.contains(t)) {
                    continue;
                }
                let leaves = self.leaves_at(slot, i);
                let holds = wanted.iter().all(|w| {
                    leaves
                        .iter()
                        .any(|l| l.owned && l.key == w.key && l.name == w.name && l.args == w.args)
                });
                if !holds {
                    continue;
                }
                let has_keys = rep_keys.iter().all(|k| {
                    *k == "__typename" || leaves.iter().any(|l| l.key == *k && l.args.is_empty())
                });
                if has_keys {
                    found.push((slot, i, slot));
                    continue;
                }
                // objects at an entity fetch's own path: their keys came in the
                // representations, from the parent fetch's objects at the same path
                if slot < n {
                    continue;
                }
                let parent = p.fetches[(slot - n) as usize].parent;
                let j = self.parent_at(slot, parent);
                if j == NONE {
                    continue;
                }
                let leaves = self.leaves_at(parent, j as usize);
                let has_keys = rep_keys.iter().all(|k| {
                    *k == "__typename" || leaves.iter().any(|l| l.key == *k && l.args.is_empty())
                });
                if has_keys {
                    found.push((slot, i, parent));
                }
            }
        }
        let pos = |f: u32| self.positions[f as usize].as_ref().unwrap();
        let describe = self.describe;
        let found: Vec<(u32, Segs<'a>, Vec<u8>, u32)> = found
            .into_iter()
            .map(|(f, i, k)| {
                let lists = if describe {
                    pos(f).lists(i)
                } else {
                    Vec::new()
                };
                (f, pos(f).path(i), lists, k)
            })
            .collect();
        let mut sources = Vec::new();
        let mut described_sources = Vec::new();
        for (f, segs, lists, k) in found {
            let Some((path, c)) = self.path_of(&segs) else {
                continue;
            };
            let keys = &self.classes_out[c as usize].keys;
            let src_copy: Vec<u16> = wanted.iter().map(|w| Key::index_in(keys, w.key)).collect();
            if src_copy.contains(&NO_FIELD) {
                continue;
            }
            let typename = self.classes_out[c as usize].typename;
            // the representation's fields as found under the source: only the fields of
            // `reps` matter here, and the alias has a single one
            let mut src_fields = Vec::new();
            self.rep_fields(key_sel, c, false, &mut src_fields);
            for q in &rep.requiring_fields {
                let sel = &s.requires[&(*q, fetch.sg)];
                self.rep_fields(sel, c, true, &mut src_fields);
                let mut types = s.possible_all(rep.ty).to_vec();
                types.push(rep.ty);
                self.rep_top_on(sel, &types, c, &mut src_fields);
            }
            if src_fields
                .iter()
                .any(|f| f.field == NO_FIELD || !f.fallback_cells.is_empty())
            {
                continue;
            }
            // slots past the fetches stand for the fetch `slot - n`
            for x in [f % n, k % n] {
                if !used.contains(&x) {
                    used.push(x);
                }
            }
            sources.push(ReuseSource {
                path,
                typename,
                reps: Box::new([src_fields.into()]),
                copy: src_copy.into(),
            });
            if describe {
                let steps = segs.iter().zip(&lists).map(|(&(key, on), &list)| {
                    let on = (on != NONE).then(|| s.type_name(on).into());
                    (key.into(), on, list)
                });
                described_sources.push(steps.collect());
            }
        }
        if sources.is_empty() {
            return None;
        }
        if describe {
            self.last_described = Some(DescribedReuse {
                request: 0,
                alias: 0,
                ty: s.type_name(rep.ty).into(),
                sources: described_sources,
                copy: wanted
                    .iter()
                    .map(|w| (w.key.into(), s.names.name(w.name).into()))
                    .collect(),
            });
        }
        Some(Box::new(Reuse {
            copy: copy.into(),
            sources: sources.into(),
        }))
    }

    fn pos(&self, slot: u32) -> &Positions<'a> {
        self.positions[slot as usize].as_ref().unwrap()
    }

    /// Where the parent fetch's objects sit at an own-path slot's path, found once
    fn parent_at(&mut self, slot: u32, parent: u32) -> u32 {
        if let Some(j) = self.pos(slot).parent_at {
            return j;
        }
        self.positions_of(parent);
        let (own, par) = (self.pos(slot), self.pos(parent));
        let j = (0..par.at.len())
            .find(|&j| Positions::same_path(own, 0, par, j))
            .map_or(NONE, |j| j as u32);
        self.positions[slot as usize].as_mut().unwrap().parent_at = Some(j);
        j
    }

    /// The leaf fields at position `i` of `slot`, found once
    fn leaves_at(&mut self, slot: u32, i: usize) -> &[Leaf<'a>] {
        // taken out while its leaves fill in, put back below
        let mut positions = self.positions[slot as usize].take().unwrap();
        let at = &positions.at[i];
        let (start, end) = match at.leaves {
            Some(r) => r,
            None => {
                let (first, ret, sg) = (at.first, at.ret, at.sg);
                let mut nodes = Vec::new();
                let _ = self.children_through_on(first, false, &mut nodes);
                let start = positions.leaves.len() as u32;
                positions
                    .leaves
                    .extend(nodes.iter().filter_map(|&c| self.leaf(c, ret, sg)));
                let r = (start, positions.leaves.len() as u32);
                positions.at[i].leaves = Some(r);
                r
            }
        };
        let positions = self.positions[slot as usize].insert(positions);
        &positions.leaves[start as usize..end as usize]
    }

    /// The object positions fetch `f` fills, found once
    fn positions_of(&mut self, f: u32) {
        let n = self.p.fetches.len();
        if self.positions.len() < 2 * n {
            self.positions.resize_with(2 * n, || None);
        }
        if self.positions[f as usize].is_some() {
            return;
        }
        let p = self.p;
        // slots past the fetches: an entity fetch's own path only, see `reuse`
        if f as usize >= n {
            let x = &p.fetches[f as usize - n];
            let mut out = Positions::default();
            for (k, list, on) in p.paths.segments(x.path) {
                out.segs.push((p.key_name(k), on));
                out.seg_lists.push(list);
            }
            if let (true, Some(seg)) = (x.reps.len() == 1, out.segs.pop()) {
                out.at.push(Position {
                    parent: NONE,
                    seg,
                    list: out.seg_lists.pop().unwrap_or(0),
                    possible: x.reps[0].types(),
                    first: p.nodes[x.root as usize].first_child,
                    ret: x.reps[0].ty,
                    sg: x.sg,
                    leaves: None,
                });
            }
            self.positions[f as usize] = Some(out);
            return;
        }
        let x = &p.fetches[f as usize];
        let ty = if x.parent == NONE { p.root_ty() } else { NONE };
        let mut out = Positions::default();
        for (k, list, on) in p.paths.segments(x.path) {
            out.segs.push((p.key_name(k), on));
            out.seg_lists.push(list);
        }
        self.find_positions(
            p.nodes[x.root as usize].first_child,
            ty,
            NONE,
            x.sg,
            NONE,
            &mut out,
        );
        self.positions[f as usize] = Some(out);
    }

    /// The nodes from `n` on, with `... on T` wrappers and selections planned once opened.
    /// Anything else that wraps fields (conditions): `None` when `strict`, else left out (a
    /// source may hold less than it shows, never more).
    fn children_through_on(&self, mut n: u32, strict: bool, out: &mut Vec<u32>) -> Option<()> {
        let p = self.p;
        while n != NONE {
            let node = &p.nodes[n as usize];
            match node.kind {
                SelectionKind::On(_) => self.children_through_on(node.first_child, strict, out)?,
                // a selection planned once, printed as a fragment
                SelectionKind::Unit(root, _) | SelectionKind::Shared(root, _) => {
                    self.children_through_on(p.nodes[root as usize].first_child, strict, out)?
                }
                // a fragment's body, planned once per subgraph
                SelectionKind::Spread(variant, _) => {
                    let root = p.variants[variant as usize].root;
                    self.children_through_on(p.nodes[root as usize].first_child, strict, out)?
                }
                SelectionKind::Field(_) | SelectionKind::Added(_) => out.push(n),
                _ if strict => return None,
                _ => {}
            }
            n = node.next_sibling;
        }
        Some(())
    }

    /// A leaf field node: its key, schema name and arguments as written, and whether `sg`
    /// resolves it on `ty` itself (not through `@provides`). `None` for an object.
    fn leaf(&self, n: u32, ty: TypeId, sg: u16) -> Option<Leaf<'a>> {
        let (p, s, op) = (self.p, self.s, self.op);
        let node = &p.nodes[n as usize];
        if node.first_child != NONE {
            return None;
        }
        let owned = |name: u32| ty != NONE && s.field(ty, name).is_some_and(|f| s.owns(f, sg));
        match node.kind {
            SelectionKind::Field(fid) => {
                let f = &op.fields[fid as usize];
                Some(Leaf {
                    key: op.keys.name(f.key),
                    name: f.name,
                    args: &op.src[f.args.0 as usize..f.args.1 as usize],
                    owned: owned(f.name),
                })
            }
            SelectionKind::Added(nm) => Some(Leaf {
                key: s.names.name(nm),
                name: nm,
                args: "",
                owned: owned(nm),
            }),
            _ => None,
        }
    }

    /// Walks a fetch's selection for the objects it fills, with their leaf fields
    fn find_positions(
        &self,
        mut n: u32,
        ty: TypeId,
        on: TypeId,
        sg: u16,
        parent: u32,
        out: &mut Positions<'a>,
    ) {
        let (p, s, op) = (self.p, self.s, self.op);
        while n != NONE {
            let node = &p.nodes[n as usize];
            match node.kind {
                SelectionKind::On(t) => {
                    self.find_positions(node.first_child, t, t, sg, parent, out)
                }
                SelectionKind::Unit(root, _) | SelectionKind::Shared(root, _) => {
                    let first = p.nodes[root as usize].first_child;
                    self.find_positions(first, ty, on, sg, parent, out);
                }
                SelectionKind::Spread(variant, _) => {
                    let first = p.nodes[p.variants[variant as usize].root as usize].first_child;
                    self.find_positions(first, ty, on, sg, parent, out);
                }
                SelectionKind::Field(fid) if node.first_child != NONE && ty != NONE => {
                    let f = &op.fields[fid as usize];
                    if let Some(fd) = s.field(ty, f.name) {
                        let ret = s.fields[fd as usize].ret;
                        // objects without leaves never match: no need to skip them here
                        let at = out.at.len() as u32;
                        out.at.push(Position {
                            parent,
                            seg: (op.keys.name(f.key), on),
                            list: s.fields[fd as usize].flags >> LIST_SHIFT,
                            possible: s.possible_all(ret),
                            first: node.first_child,
                            ret,
                            sg,
                            leaves: None,
                        });
                        self.find_positions(node.first_child, ret, NONE, sg, at, out);
                    }
                }
                _ => {}
            }
            n = node.next_sibling;
        }
    }

    /// The store path and class of the objects at `segs` (response keys, type conditions)
    fn path_of(&mut self, segs: &[(&str, TypeId)]) -> Option<(Path, u32)> {
        let mut steps = Vec::with_capacity(segs.len());
        let mut class = self.final_class(0);
        for &(key, on) in segs {
            let on = if on == NONE {
                NO_SET
            } else {
                self.type_set(on)
            };
            let keys = &self.classes_out[class as usize].keys;
            let field = Key::index_in(keys, key);
            if field == NO_FIELD {
                return None;
            }
            steps.push(Step { on, field });
            class = keys[field as usize].child;
            if class == NO_CLASS {
                return None;
            }
        }
        Some((steps.into(), class))
    }

    /// The field of key id `k` in final class `class`
    pub(crate) fn field_of(&self, class: u32, k: u32) -> u16 {
        let kids = &self.class_kids[class as usize];
        kids.binary_search_by_key(&k, |e| e.0)
            .map_or(NO_FIELD, |i| kids[i].1)
    }

    fn final_class(&mut self, c: u32) -> u32 {
        let r = self.find(c);
        self.final_ids[r as usize]
    }

    // ---- requests ---------------------------------------------------------------------------

    fn requests(
        &mut self,
        requests: &[Printed],
        printed: &[FetchAt],
        entity_classes: &[Vec<u32>],
    ) -> Vec<RequestTemplate> {
        let p = self.p;
        let owner = |f: u32| printed[f as usize].request;
        let mut out = Vec::with_capacity(requests.len());
        // per request, the requests it waits for, directly or through others
        let mut closures: Vec<Vec<bool>> = Vec::with_capacity(requests.len());
        for (i, r) in requests.iter().enumerate() {
            let first = &p.fetches[r.aliases[0].fetches[0] as usize];
            let mut deps: Vec<u32> = Vec::new();
            for &f in r.aliases.iter().flat_map(|a| &a.fetches) {
                let x = &p.fetches[f as usize];
                for &d in std::iter::once(&x.parent).chain(&x.extra_dependencies) {
                    if d == NONE || owner(d) == i as u32 {
                        continue;
                    }
                    if !deps.contains(&owner(d)) {
                        deps.push(owner(d));
                    }
                }
            }
            let at_root = !r.entity && !first.is_nested_query;
            // a mutation field starts once everything before it is done
            if at_root && p.op.mutation {
                for (j, earlier) in requests[..i].iter().enumerate() {
                    if earlier.wave < r.wave && !deps.contains(&(j as u32)) {
                        deps.push(j as u32);
                    }
                }
            }
            let mut closure = vec![false; requests.len()];
            for &d in &deps {
                closure[d as usize] = true;
                if let Some(c) = closures.get(d as usize) {
                    for (j, &on) in c.iter().enumerate() {
                        closure[j] |= on;
                    }
                }
            }
            let mut head = Vec::with_capacity(r.text.len() + 32);
            head.extend_from_slice(b"{\"query\":");
            json_string(&mut head, &r.text);
            head.extend_from_slice(b",\"variables\":{");
            // declared ones only, as the printer listed them: `vars` starts with them, in order
            let vars: Box<[u16]> = r.vars.as_slice().into();
            let root_cells = if at_root {
                self.root_cells(r)
            } else {
                Box::default()
            };
            let mut ctx = None;
            let (when, class, kind) = if !r.entity {
                let when = self.when(&r.aliases[0].fetches);
                if at_root {
                    (when, self.final_class(0), RequestKind::Root)
                } else {
                    let c = self.path_class(first.path);
                    let path = self.path(first.path);
                    (when, self.final_class(c), RequestKind::Query(path))
                }
            } else {
                let mut aliases = Vec::with_capacity(r.aliases.len());
                let single = r.aliases.len() == 1;
                let mut data_keys = Vec::with_capacity(r.aliases.len());
                // what the request's dependencies fetch, the same for every alias, and some
                // fetches of earlier-wave requests (below): copying from one of those makes the
                // request wait for it too, which can't make it later than its wave
                let sources: Vec<u32> = (0..p.fetches.len() as u32)
                    .filter(|&f| self.reuse && closure[owner(f) as usize])
                    .collect();
                // as `reuse` takes them: a fetch, or `n + fetch` for an entity fetch's own path
                let n = p.fetches.len() as u32;
                let mut earlier = Vec::new();
                for (j, e) in requests.iter().enumerate().filter(|_| self.reuse) {
                    if closure[j] || e.wave >= r.wave {
                        continue;
                    }
                    // root fetches whole, from any subgraph; entity fetches to the same
                    // subgraph right below one (as the planner counts sources), only the
                    // objects at their own path: see `reuse`
                    for &f in e.aliases.iter().flat_map(|a| &a.fetches) {
                        let x = &p.fetches[f as usize];
                        if !x.is_entity() {
                            earlier.push(f);
                        } else if x.sg == first.sg && !p.fetches[x.parent as usize].is_entity() {
                            earlier.push(n + f);
                        }
                    }
                }
                let mut used = Vec::new();
                let mut name = String::new();
                let mut var_key = Vec::new();
                for (a, alias) in r.aliases.iter().enumerate() {
                    let class = self.final_class(entity_classes[i][a]);
                    name.clear();
                    var_key.clear();
                    if single {
                        name.push_str("_entities");
                        var_key.extend_from_slice(b"\"representations\":");
                    } else {
                        name.push_str("_e");
                        name.push_str(&a.to_string());
                        json_string(&mut var_key, &p.batch_reps_name(a));
                        var_key.push(b':');
                    }
                    let reps = self.reps(&alias.fetches, class);
                    let mut paths: Vec<Path> = Vec::new();
                    for &f in &alias.fetches {
                        paths.push(self.path(p.fetches[f as usize].path));
                    }
                    let reuse = if self.reuse {
                        self.reuse(&alias.fetches, class, &reps, &sources, &earlier, &mut used)
                    } else {
                        None
                    };
                    if let Some(mut d) = self.last_described.take() {
                        d.request = i as u32;
                        d.alias = a as u32;
                        self.described.push(d);
                    }
                    data_keys.push(Key::new(&name, class, data_keys.len()));
                    let ctx = self.ctx_vars(&alias.fetches);
                    aliases.push(Alias {
                        ctx,
                        reuse,
                        var_key: var_key.as_slice().into(),
                        field: a as u16,
                        when: self.when(&alias.fetches),
                        affected: (!single && alias.fetches.len() == 1)
                            .then(|| self.affected_path(p.fetches[alias.fetches[0] as usize].path)),
                        paths: paths.into(),
                        class,
                        reps: reps.into(),
                    });
                }
                for f in used {
                    let o = owner(f);
                    if closure[o as usize] {
                        continue;
                    }
                    deps.push(o);
                    closure[o as usize] = true;
                    for (j, &on) in closures[o as usize].iter().enumerate() {
                        closure[j] |= on;
                    }
                }
                ctx = self.ctx_req(&r.text, &aliases, &data_keys);
                // `data` of an entity request: one key per alias
                let class = self.classes_out.len() as u32;
                self.classes_out.push(StoreClass {
                    keys: data_keys.into(),
                    typename: NO_FIELD,
                    guesses: 0,
                });
                (None, class, RequestKind::Entities(aliases.into()))
            };
            // a request carrying fetches at several paths names none of them
            let one_path = r
                .aliases
                .iter()
                .flat_map(|a| &a.fetches)
                .all(|&f| p.fetches[f as usize].path == first.path);
            let affected_path = (!at_root && one_path).then(|| self.affected_path(first.path));
            out.push(RequestTemplate {
                affected_path,
                root_cells,
                dependents: Box::new([]),
                last_body_size: Default::default(),
                sg: r.sg,
                sg_name: self.s.sg_names[r.sg as usize].into(),
                body_prefix: head.into(),
                vars,
                deps: deps.into(),
                when,
                class,
                kind,
                ctx,
            });
            closures.push(closure);
        }
        for i in 0..out.len() {
            let dependents: Vec<u32> = (0..out.len() as u32)
                .filter(|&j| out[j as usize].deps.contains(&(i as u32)))
                .collect();
            out[i].dependents = dependents.into();
        }
        out
    }

    /// How an entity request with @fromContext values goes out, `None` without any
    #[cold]
    fn ctx_req(&mut self, text: &str, aliases: &[Alias], data_keys: &[Key]) -> Option<Box<CtxReq>> {
        if aliases.iter().all(|a| a.ctx.is_empty()) {
            return None;
        }
        let name = |k: &[u8]| String::from_utf8_lossy(&k[1..k.len() - 2]).into_owned();
        let mut grouped = Vec::new();
        let mut one_per_wave = false;
        for a in aliases {
            grouped.push(name(&a.var_key));
            for v in a.ctx.iter().flatten() {
                grouped.push(name(&v.json_key));
                one_per_wave |= v.non_null;
            }
        }
        let tpl = ctx_template(text, &grouped);
        let (shared, defs, fields, frags) = tpl.unwrap_or_default();
        let mut keys = Vec::with_capacity(GROUP_WAVES * aliases.len());
        for k in 0..GROUP_WAVES {
            for (a, alias) in aliases.iter().enumerate() {
                let cell = keys.len();
                keys.push(Key::new(
                    &format!("{}_{k}", data_keys[a].name()),
                    alias.class,
                    cell,
                ));
            }
        }
        let class = self.classes_out.len() as u32;
        self.classes_out.push(StoreClass {
            keys: keys.into(),
            typename: NO_FIELD,
            guesses: 0,
        });
        let mut by_type = Vec::new();
        let all: Vec<&[u8]> = aliases
            .iter()
            .flat_map(|a| a.reps.iter().flat_map(|r| r.names.iter().map(|n| &n[..])))
            .collect();
        if one_per_wave && aliases.len() == 1 && all.len() > 1 {
            let alias = &aliases[0];
            for &ty in &all {
                let Some(text) = only_types(text, ty, &all) else {
                    by_type.clear();
                    break;
                };
                let mut head = b"{\"query\":".to_vec();
                json_string(&mut head, &text);
                head.extend_from_slice(b",\"variables\":{");
                let vars: Vec<u16> = alias.ctx[0]
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| uses_var(&text, &name(&v.json_key)))
                    .map(|(k, _)| k as u16)
                    .collect();
                by_type.push((ty.into(), head.into(), vars.into()));
            }
        }
        Some(Box::new(CtxReq {
            by_type: by_type.into(),
            one_per_wave: one_per_wave || fields.is_empty(),
            waves_per_request: GROUP_WAVES,
            class,
            shared: shared.into(),
            defs: defs.into(),
            fields: fields.into(),
            frags: frags.into(),
            name: None,
        }))
    }

    /// The @fromContext variables of each fetch, empty when none has any.
    fn ctx_vars(&mut self, fetches: &[u32]) -> Box<[Box<[CtxVar]>]> {
        let p = self.p;
        if fetches
            .iter()
            .all(|&f| p.fetches[f as usize].ctx.is_empty())
        {
            return Box::default();
        }
        fetches.iter().map(|&f| self.ctx_of(f)).collect()
    }

    #[cold]
    fn ctx_of(&mut self, f: u32) -> Box<[CtxVar]> {
        let (p, s) = (self.p, self.s);
        let x = &p.fetches[f as usize];
        let mut out = Vec::new();
        for (k, &(fd, j, anc)) in x.ctx.iter().enumerate() {
            let a = &s.ctx_args[&(fd, x.sg)][j as usize];
            let mut depth = 0u16;
            let mut n = anc;
            while n != 0 {
                depth += 1;
                n = p.paths.nodes[n as usize].0;
            }
            let class = self.path_class(anc);
            let class = self.final_class(class);
            // only an ancestor of a type that sets the context gives a value: one above can be
            // of another type, the value then comes from a farther one or is null
            let sets = s
                .ctx_of
                .get(&p.path_type(anc))
                .is_some_and(|c| c.contains(&a.ctx));
            let on = if !sets
                && class != NO_CLASS
                && self.classes_out[class as usize].typename != NO_FIELD
            {
                self.ctx_type_set(a.ctx)
            } else {
                NO_SET
            };
            let mut sources = Vec::new();
            self.ctx_sources(&a.sel, class, on, &mut Vec::new(), &mut sources);
            let mut json_key = Vec::new();
            json_string(&mut json_key, &p.ctx_name(f, k));
            json_key.push(b':');
            out.push(CtxVar {
                json_key: json_key.into(),
                depth,
                sources: sources.into(),
                non_null: a.ty.ends_with('!'),
            });
        }
        out.into()
    }

    /// The steps to each leaf of a context selection, from objects of `class`.
    fn ctx_sources(
        &mut self,
        sel: &KeySel,
        class: u32,
        on: u32,
        prefix: &mut Vec<Step>,
        out: &mut Vec<Path>,
    ) {
        let s = self.s;
        if class == NO_CLASS {
            return;
        }
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            // where the planner wrote it: under its own name, or aliased when a client field
            // took the name
            let args = sel.fargs.get(i).map_or("", |a| a.as_str());
            let key: std::borrow::Cow<str> = if !args.is_empty() || self.p.is_alias(*n) {
                self.p.added_key(*n, args).into()
            } else {
                s.names.name(*n).into()
            };
            let keys = &self.classes_out[class as usize].keys;
            let mut field = Key::index_in(keys, &key);
            if field == NO_FIELD && key == "__typename" {
                field = self.classes_out[class as usize].typename;
            }
            if field == NO_FIELD {
                continue;
            }
            let child = keys[field as usize].child;
            prefix.push(Step { on, field });
            if sub.fields.is_empty() && sub.on.is_empty() {
                out.push(prefix.as_slice().into());
            } else {
                self.ctx_sources(sub, child, NO_SET, prefix, out);
            }
            prefix.pop();
        }
        for (t, sub) in &sel.on {
            let ty = s.type_of_name.get(t).copied().unwrap_or(NONE);
            if ty == NONE {
                continue;
            }
            let set = self.type_set(ty);
            self.ctx_sources(sub, class, set, prefix, out);
        }
    }

    /// When the fetches run, as condition ids.
    fn when(&mut self, fetches: &[u32]) -> RunConditions {
        let mut roots = Vec::new();
        for &f in fetches {
            self.collect_activation_roots(f, &mut roots);
        }
        self.when_of(roots)
    }

    /// The selections that make fetch `f` run: its own, or for a fetch of keys only
    /// (`cond::keys_only`) those of the fetches that need it
    fn collect_activation_roots(&self, f: u32, out: &mut Vec<u32>) {
        let p = self.p;
        let root = p.fetches[f as usize].root;
        if !cond::keys_only(p, root) {
            return out.push(root);
        }
        let start = out.len();
        for (g, x) in p.fetches.iter().enumerate() {
            if x.parent == f || x.extra_dependencies.contains(&f) {
                self.collect_activation_roots(g as u32, out);
            }
        }
        if out.len() == start {
            out.push(root);
        }
    }

    /// When entities of `types` are asked anything: the `... on T` parts of the fetches
    /// that match them.
    fn rep_when(&mut self, fetches: &[u32], types: &[TypeId]) -> RunConditions {
        let parts = self.rep_parts(fetches, types)?;
        self.when_of(parts)
    }

    /// `rep_when` for entities of one object type: escaped fields asked for only on other
    /// object types don't count.
    fn obj_when(&mut self, fetches: &[u32], obj: TypeId) -> RunConditions {
        let parts = self.rep_parts(fetches, &[obj])?;
        let w = cond::any_of_for(self.p, parts, &[obj]);
        self.when_from(w)
    }

    /// The `... on T` parts of the fetches that match `types`, `None` when a fetch isn't split
    /// by type (its own condition covers it).
    fn rep_parts(&self, fetches: &[u32], types: &[TypeId]) -> Option<Vec<u32>> {
        let (p, s) = (self.p, self.s);
        let mut parts = Vec::new();
        for &f in fetches {
            for c in p.children(p.fetches[f as usize].root) {
                let SelectionKind::On(t) = p.nodes[c as usize].kind else {
                    return None; // not split by type: the fetch's own condition covers it
                };
                let hit = |t: &TypeId| types.binary_search(t).is_ok();
                if hit(&t) || s.possible_all(t).iter().any(hit) {
                    parts.push(c);
                }
            }
        }
        Some(parts)
    }

    fn when_of(&mut self, nodes: impl IntoIterator<Item = u32>) -> RunConditions {
        let w = cond::any_of(self.p, nodes);
        self.when_from(w)
    }

    fn when_from(&mut self, w: cond::RunsWhen) -> RunConditions {
        let w = w?;
        let mut ids: Vec<u32> = Vec::with_capacity(w.len());
        for chain in w {
            let id = self.cond_of(&chain);
            if id == 0 {
                return None;
            }
            if id != NEVER && !ids.contains(&id) {
                ids.push(id);
            }
        }
        Some(ids.into())
    }

    fn cond_of(&mut self, chain: &[Atom]) -> u32 {
        let mut atoms: Vec<(u16, bool)> =
            chain.iter().map(|a| (self.var_id(a.var), a.want)).collect();
        self.intern_cond(&mut atoms)
    }

    fn var_id(&mut self, name: &str) -> u16 {
        if let Some(i) = self.vars.iter().position(|v| &*v.name == name) {
            return i as u16;
        }
        // not declared: never true
        self.vars.push(Var {
            name: name.into(),
            json_key: format!("\"{name}\":").into_bytes().into(),
            default_bool: None,
            none_of: None,
        });
        (self.vars.len() - 1) as u16
    }

    fn intern_cond(&mut self, atoms: &mut Vec<(u16, bool)>) -> u32 {
        atoms.sort_unstable();
        atoms.dedup();
        if atoms.windows(2).any(|w| w[0].0 == w[1].0) {
            return NEVER;
        }
        if let Some(&id) = self.cond_ids.get(atoms) {
            return id;
        }
        let id = self.conds.len() as u32;
        self.conds.push(atoms.clone().into());
        self.cond_ids.insert(atoms.clone(), id);
        id
    }

    /// `a` and `b`
    pub(crate) fn and(&mut self, a: u32, b: u32) -> u32 {
        if a == NEVER || b == NEVER {
            return NEVER;
        }
        if a == 0 {
            return b;
        }
        if b == 0 || a == b {
            return a;
        }
        let mut atoms: Vec<(u16, bool)> = self.conds[a as usize]
            .iter()
            .chain(self.conds[b as usize].iter())
            .copied()
            .collect();
        self.intern_cond(&mut atoms)
    }

    /// `cond` with the block of the `@defer` in `dirs`, when there's one: the fragment `frag`
    /// sits under `cond`, its fields are written in the block's part. Its anchor goes to the
    /// layout being built.
    pub(crate) fn defer_block(&mut self, frag: u32, dirs: Span, cond: u32, types: u32) -> u32 {
        if dirs.0 == dirs.1 {
            return cond;
        }
        let Some((label, var)) = defer_dir(self.op.text(dirs)) else {
            return cond;
        };
        let parent = innermost(&self.conds[cond as usize]);
        let block = match self.block_ids.get(&(frag, parent)) {
            Some(&b) => b,
            None => {
                let var = var.map(|v| self.var_id(v));
                let b = self.blocks.len() as u32;
                self.blocks.push(DeferBlock {
                    parent,
                    frag,
                    label,
                    var,
                    conds: Vec::new(),
                });
                self.block_ids.insert((frag, parent), b);
                b
            }
        };
        if !self.blocks[block as usize].conds.contains(&cond) {
            self.blocks[block as usize].conds.push(cond);
        }
        self.anchors
            .push(crate::executor::projection::plan::layout::DeferAnchor { block, cond, types });
        let atom = self.intern_cond(&mut vec![(DEFER_ATOM + block as u16, true)]);
        self.and(cond, atom)
    }

    /// The condition of the `@include`/`@skip` in `dirs`.
    pub(crate) fn dirs(&mut self, dirs: Span) -> u32 {
        use crate::query_planner::planner::cond::{parse_dir, Value};
        if dirs.0 == dirs.1 {
            return 0;
        }
        let mut atoms = Vec::new();
        for span in crate::query_planner::planner::plan::cond_dirs(self.op, dirs) {
            match parse_dir(self.op.text(span)) {
                Some((include, Value::Var(var))) => atoms.push((self.var_id(var), include)),
                Some((include, Value::Lit(v))) if v != include => return NEVER,
                _ => {}
            }
        }
        if atoms.is_empty() {
            return 0;
        }
        self.intern_cond(&mut atoms)
    }

    /// A path program: the cells from the root to the objects at `path` (final classes).
    fn path(&mut self, path: u32) -> Path {
        let nodes = &self.p.paths.nodes;
        let mut chain = std::mem::take(&mut self.chain);
        chain.clear();
        let mut n = path;
        while n != 0 {
            chain.push(n);
            n = nodes[n as usize].0;
        }
        let mut steps = Vec::with_capacity(chain.len());
        let mut class = self.final_class(0);
        for &n in chain.iter().rev() {
            // a node's prefix always ends at the same class, so its step is the same too
            let (step, next) = match self.path_steps[n as usize] {
                Some(x) => x,
                None => {
                    let x = self.path_step(n, class);
                    self.path_steps[n as usize] = Some(x);
                    x
                }
            };
            steps.push(step);
            class = next;
            if class == NO_CLASS {
                break;
            }
        }
        self.chain = chain;
        steps.into()
    }

    /// The step of path node `n` from objects of `class`, and the class under it
    fn path_step(&mut self, n: u32, class: u32) -> (Step, u32) {
        let (_, key, _, on) = self.p.paths.nodes[n as usize];
        let on = if on == NONE {
            NO_SET
        } else {
            self.type_set(on)
        };
        let keys = &self.classes_out[class as usize].keys;
        let field = if (key as usize) < self.op.keys.names.len() {
            self.field_of(class, key)
        } else {
            Key::index_in(keys, self.p.key_name(key))
        };
        let next = if field == NO_FIELD {
            NO_CLASS
        } else {
            keys[field as usize].child
        };
        (Step { on, field }, next)
    }

    /// `users.@.reviews`, a type condition as `|[T].` before its field
    fn affected_path(&self, path: u32) -> Box<str> {
        let mut out = String::new();
        for (key, list, on) in self.p.paths.segments(path) {
            if on != NONE {
                out.push_str("|[");
                out.push_str(self.s.type_name(on));
                out.push_str("].");
            } else if !out.is_empty() {
                out.push('.');
            }
            out.push_str(self.p.key_name(key));
            for _ in 0..list {
                out.push_str(".@");
            }
        }
        out.into()
    }

    /// The names of the types that set context `cx`, and of their object types
    #[cold]
    fn ctx_type_set(&mut self, cx: u32) -> u32 {
        let s = self.s;
        let mut names: Vec<Box<[u8]>> = Vec::new();
        for (&t, cxs) in s.ctx_of.iter() {
            if !cxs.contains(&cx) {
                continue;
            }
            names.push(quoted(s.type_name(t)));
            for &o in s.possible_all(t) {
                names.push(quoted(s.type_name(o)));
            }
        }
        names.sort();
        names.dedup();
        let id = self.type_sets.len() as u32;
        self.type_sets.push(names.into());
        id
    }

    /// The names of `t` and its object types
    fn type_set(&mut self, t: TypeId) -> u32 {
        if let Some(&id) = self.type_set_ids.get(&t) {
            return id;
        }
        let s = self.s;
        let mut names: Vec<Box<[u8]>> = vec![quoted(s.type_name(t))];
        for &o in s.possible_all(t) {
            if o != t {
                names.push(quoted(s.type_name(o)));
            }
        }
        let id = self.type_sets.len() as u32;
        self.type_sets.push(names.into());
        self.type_set_ids.insert(t, id);
        id
    }

    /// The representations of an alias's fetches, per type.
    fn reps(&mut self, fetches: &[u32], class: u32) -> Vec<RepresentationTemplate> {
        let (p, s) = (self.p, self.s);
        let mut out: Vec<RepresentationTemplate> = Vec::new();
        let mut built: Vec<Vec<TypeId>> = Vec::new();
        for &f in fetches {
            let x = &p.fetches[f as usize];
            for r in &x.reps {
                let mut types: Vec<TypeId> = Vec::new();
                for &t in r.types() {
                    types.extend(s.possible_all(t));
                    types.push(t);
                }
                types.sort_unstable();
                types.dedup();
                // the first rep of a type set wins, the rest aren't built at all
                if self.objs_narrowed {
                    // split reps don't hold the whole set: remember it apart
                    if built.contains(&types) {
                        continue;
                    }
                    built.push(types.clone());
                } else if out.iter().any(|o| *o.types == *types) {
                    continue;
                }
                let mut fields = Vec::new();
                self.rep_fields(
                    &s.ty(r.ty).keys[r.key as usize].sel,
                    class,
                    false,
                    &mut fields,
                );
                for q in &r.requiring_fields {
                    let sel = &s.requires[&(*q, x.sg)];
                    self.rep_fields(sel, class, true, &mut fields);
                    self.rep_top_on(sel, &types, class, &mut fields);
                }
                let when = self.rep_when(fetches, &types);
                let send_as = if s.is_iobj(r.ty, x.sg) {
                    quoted(s.type_name(r.ty))
                } else {
                    Box::default()
                };
                let Some(groups) = self.split_by_when(fetches, &types, &when) else {
                    out.push(RepresentationTemplate {
                        names: types.iter().map(|&t| quoted(s.type_name(t))).collect(),
                        types: types.into(),
                        fields: fields.into(),
                        when,
                        send_as,
                    });
                    continue;
                };
                let fields: Box<[RepresentationField]> = fields.into();
                for (types, when) in groups {
                    out.push(RepresentationTemplate {
                        names: types.iter().map(|&t| quoted(s.type_name(t))).collect(),
                        types: types.into(),
                        fields: fields.clone(),
                        when,
                        send_as: send_as.clone(),
                    });
                }
            }
        }
        out
    }

    /// One rep per group of object types whose entities are asked for under the same
    /// conditions: an object type no switched-on part asks about isn't sent. Abstract types
    /// stay with the conditions of the whole set. `None`: one rep for all of `types`.
    fn split_by_when(
        &mut self,
        fetches: &[u32],
        types: &[TypeId],
        when: &RunConditions,
    ) -> Option<Vec<(Vec<TypeId>, RunConditions)>> {
        if !self.objs_narrowed || when.is_none() {
            return None;
        }
        let s = self.s;
        let mut groups: Vec<(Vec<TypeId>, RunConditions)> = Vec::new();
        let mut rest = Vec::new();
        for &t in types {
            if !s.is_object(t) {
                rest.push(t);
                continue;
            }
            let w = self.obj_when(fetches, t);
            match groups.iter_mut().find(|g| g.1 == w) {
                Some(g) => g.0.push(t),
                None => groups.push((vec![t], w)),
            }
        }
        if groups.len() < 2 {
            return None;
        }
        if !rest.is_empty() {
            groups.push((rest, when.clone()));
        }
        Some(groups)
    }

    fn rep_fields(
        &mut self,
        sel: &KeySel,
        class: u32,
        nullable: bool,
        out: &mut Vec<RepresentationField>,
    ) {
        let (p, s) = (self.p, self.s);
        let fc = class;
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            let name = s.names.name(*n);
            let args = sel.fargs.get(i).map_or("", |a| a.as_str());
            let key: std::borrow::Cow<str> = if !args.is_empty() || p.is_alias(*n) {
                p.added_key(*n, args).into()
            } else {
                name.into()
            };
            let mut field = Key::index_in(&self.classes_out[fc as usize].keys, &key);
            let mut alts: Vec<u16> = Vec::new();
            if args.is_empty() {
                for &(_, tag) in p.apart_tags.iter().filter(|x| x.0 == *n) {
                    let a = Key::index_in(
                        &self.classes_out[fc as usize].keys,
                        &req_alias(name, "", tag),
                    );
                    if a != NO_FIELD {
                        alts.push(a);
                    }
                }
            }
            if field == NO_FIELD && !alts.is_empty() {
                field = alts.remove(0);
            }
            let mut out_key = Vec::new();
            json_string(&mut out_key, name);
            out_key.push(b':');
            let child = if field == NO_FIELD {
                NO_CLASS
            } else {
                self.classes_out[fc as usize].keys[field as usize].child
            };
            // written already (a key and a @requires under the same field): add what's new
            // below it, `f { a }` + `f { b }` sends `f { a b }`
            if let Some(i) = out
                .iter()
                .position(|f| f.json_key.as_ref() == out_key.as_slice())
            {
                if child != NO_CLASS {
                    let mut fields = std::mem::take(&mut out[i].fields).into_vec();
                    self.rep_fields(sub, child, nullable, &mut fields);
                    out[i].fields = fields.into();
                    if !sub.on.is_empty() {
                        let mut on = std::mem::take(&mut out[i].on).into_vec();
                        self.rep_on(sub, None, child, nullable, &mut on);
                        out[i].on = on.into();
                        out[i].typename = true;
                    }
                }
                continue;
            }
            let mut fields = Vec::new();
            let mut on = Vec::new();
            if child != NO_CLASS && (!sub.fields.is_empty() || !sub.on.is_empty()) {
                self.rep_fields(sub, child, nullable, &mut fields);
                self.rep_on(sub, None, child, nullable, &mut on);
            }
            out.push(RepresentationField {
                json_key: out_key.into(),
                field,
                fallback_cells: alts.into(),
                fields: fields.into(),
                on: on.into(),
                typename: !sub.on.is_empty(),
                nullable,
            });
        }
    }

    /// The top-level `... on T` parts of a @requires `sel`, for a representation of `types`:
    /// a part that applies to all of them adds its fields right in (`... on Product { price }`).
    fn rep_top_on(
        &mut self,
        sel: &KeySel,
        types: &[TypeId],
        class: u32,
        fields: &mut Vec<RepresentationField>,
    ) {
        let s = self.s;
        for (t, osub) in &sel.on {
            let Some(&ty) = s.type_of_name.get(t) else {
                continue;
            };
            // ponytail: a part that applies to only some of the types is left out; per-type
            // fields at the top of a representation if an entity interface ever needs it
            if !types
                .iter()
                .all(|&o| o == ty || s.possible_all(ty).contains(&o))
            {
                continue;
            }
            self.rep_fields(osub, class, true, fields);
            self.rep_top_on(osub, types, class, fields);
        }
    }

    /// The `... on T` parts of `sel`, nested ones flattened: `... on A { ... on B { x } }`
    /// writes `x` for types both in A and B. `within`: the types the parent parts allow.
    fn rep_on(
        &mut self,
        sel: &KeySel,
        within: Option<&[TypeId]>,
        class: u32,
        nullable: bool,
        on: &mut Vec<OnType>,
    ) {
        let s = self.s;
        for (t, osub) in &sel.on {
            let ty = s.type_of_name.get(t).copied().unwrap_or(NONE);
            let mut types = s.possible_all(ty).to_vec();
            types.push(ty);
            if let Some(w) = within {
                types.retain(|t| w.binary_search(t).is_ok());
            }
            types.sort_unstable();
            let mut of = Vec::new();
            self.rep_fields(osub, class, nullable, &mut of);
            if !osub.on.is_empty() {
                self.rep_on(osub, Some(&types), class, nullable, on);
            }
            on.push((types.into(), of.into()));
        }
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

/// Whether object type `o` is in `possible` (sorted by type)
/// `"name"`: type names and enum values are compared with the raw JSON string, quotes and all
/// The innermost block among a condition's atoms, `NONE` for none. Blocks are made after their
/// parents and atoms are sorted, so it's the last atom.
pub fn innermost(atoms: &[(u16, bool)]) -> u32 {
    match atoms.last() {
        Some(&(v, _)) if v >= DEFER_ATOM => (v - DEFER_ATOM) as u32,
        _ => NONE,
    }
}

/// The `@defer` in a fragment's directives: its label and `if:` variable. `None` without one,
/// or with `if: false`.
pub(crate) fn defer_dir(text: &str) -> Option<(Option<Box<str>>, Option<&str>)> {
    defer_args(text).map(|(label, var, ..)| (label, var))
}

/// Only `@defer` on it, without `if: false`
pub(crate) fn bare_defer(text: &str) -> bool {
    defer_args(text).is_some_and(|(_, _, alone)| alone)
}

/// `@defer`'s label and `if` variable, and whether it's the only directive
type DeferArgs<'a> = (Option<Box<str>>, Option<&'a str>, bool);

/// `DeferArgs` of `text`. None: no `@defer`, or `if: false`. Read token by token: a label may
/// hold anything, `null` included.
fn defer_args(text: &str) -> Option<DeferArgs<'_>> {
    use graphql_tools::lex::{Lex, Tk};
    let mut lx = Lex::new(text);
    let mut dirs = 0;
    let mut found = None;
    while lx.tk != Tk::Eof {
        if lx.tk != Tk::P(b'@') {
            lx.bump();
            continue;
        }
        lx.bump();
        dirs += 1;
        let defer = lx.is("defer");
        lx.bump();
        if !defer || found.is_some() || lx.tk != Tk::P(b'(') {
            if defer && found.is_none() {
                found = Some((None, None));
            }
            continue;
        }
        lx.bump();
        let (mut label, mut var) = (None, None);
        while lx.tk == Tk::Name {
            let name = lx.text();
            lx.bump();
            if lx.tk != Tk::P(b':') {
                return None;
            }
            lx.bump();
            match (name, lx.tk) {
                ("label", Tk::Str) => {
                    label = Some(graphql_tools::unquote(&text[lx.start..lx.end]).into())
                }
                ("if", Tk::Name) if lx.is("false") => return None,
                ("if", Tk::P(b'$')) => {
                    lx.bump();
                    var = Some(lx.text());
                }
                _ => {}
            }
            lx.skip_group();
        }
        found = Some((label, var));
    }
    let (label, var) = found?;
    Some((label, var, dirs == 1))
}

pub(crate) fn quoted(name: &str) -> Box<[u8]> {
    let mut q = Vec::with_capacity(name.len() + 2);
    q.push(b'"');
    q.extend_from_slice(name.as_bytes());
    q.push(b'"');
    q.into()
}

/// `s` as a JSON string
/// Where the first byte that needs a JSON escape is: 8 bytes at a time while none of them
/// can be, then byte by byte.
fn next_escape(b: &[u8]) -> Option<usize> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    // a byte of `v` is 0 => its high bit in the result (bytes above it may be false hits)
    let zero = |v: u64| v.wrapping_sub(LO) & !v & HI;
    let mut i = 0;
    while let Some(chunk) = b.get(i..i + 8) {
        let v = u64::from_le_bytes(chunk.try_into().unwrap_or_default());
        let control = v.wrapping_sub(LO * 0x20) & !v & HI;
        if control | zero(v ^ (LO * b'"' as u64)) | zero(v ^ (LO * b'\\' as u64)) != 0 {
            break;
        }
        i += 8;
    }
    b[i..]
        .iter()
        .position(|&c| c == b'"' || c == b'\\' || c < 0x20)
        .map(|p| p + i)
}

pub fn json_string(out: &mut Vec<u8>, s: &str) {
    out.reserve(s.len() + 2);
    out.push(b'"');
    let mut rest = s.as_bytes();
    // copy runs between the bytes that need an escape, not byte by byte
    while let Some(i) = next_escape(rest) {
        out.extend_from_slice(&rest[..i]);
        match rest[i] {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b => out.extend_from_slice(format!("\\u{b:04x}").as_bytes()),
        }
        rest = &rest[i + 1..];
    }
    out.extend_from_slice(rest);
    out.push(b'"');
}

#[cfg(test)]
mod tests {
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
                super::RequestKind::Entities(aliases) => aliases[0].when.is_some(),
                _ => r.when.is_some(),
            }
        };
        assert!(!when("store"));
        assert!(when("info"));
        assert!(when("cost"));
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
