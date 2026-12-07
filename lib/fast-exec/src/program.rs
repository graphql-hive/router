//! What the executor runs: built once per operation from fast-qp's plan and printed requests.
//!
//! - **Store classes**: every object in the response is a block of cells of its class. A class
//!   is a set of the client's selection sets (hash-consed by fast-qp, so a fragment spread in
//!   100 places is one), with every response key any of them or any fetch writes there. Classes
//!   are merged when one parsed object has to fit both places (a batched alias at several
//!   paths), and their children with the same key along with them.
//! - **Requests**: the printed texts, ready to send, their dependencies, conditions, and for
//!   entity requests per alias the paths to the entity targets and how to write their
//!   representations.
//! - **Client layouts**: per (selection, store class, concrete type), the response keys in the
//!   order the spec's field collection gives them, each with its store cell, its condition and
//!   what kind of value it is. The writer walks these, never the data.

use fast_qp::cond::{self, Atom};
use fast_qp::lex::FxMap;
use fast_qp::op::{Op, Sel, Span};
use fast_qp::plan::{req_alias, typed_alias, PKind, Plan};
use fast_qp::print::{KeyStep, Request as Printed};
use fast_qp::schema::{KeySel, Kind, Schema, TypeId, NONE};

pub const NO_FIELD: u16 = u16::MAX;
/// No type set: a step that keeps every object
pub const NO_SET: u32 = u32::MAX;
pub const NO_CLASS: u32 = u32::MAX;
/// A condition that never holds (`@include(if: false)`, or `$a` and `!$a`)
pub const NEVER: u32 = u32::MAX;
/// `"key":` padded to a fixed window, written with one fixed-size copy
pub const KEY_WINDOW: usize = 24;

pub struct Program {
    pub classes: Vec<Class>,
    /// Slots of the parser's next-key guesses, see `Class::guesses`
    pub guesses: u32,
    pub widths: Vec<u16>,
    pub root_class: u32,
    pub requests: Vec<Request>,
    pub layouts: Vec<Layout>,
    /// For an object field: the layout per concrete type of its value
    pub children: Vec<Children>,
    pub root_layout: u32,
    pub root_ty: TypeId,
    /// The operation's variables, by id
    pub vars: Vec<Var>,
    /// Conditions as all-of atoms (variable id, wanted value); 0 always holds
    pub conds: Vec<Box<[(u16, bool)]>>,
    /// Enum values, by `Entry::child` of an enum leaf
    pub enums: Vec<Box<[Box<[u8]>]>>,
    pub mutation: bool,
    pub root_type: Box<str>,
    /// Type names a step keeps (an abstract type's objects, or one object type)
    pub type_sets: Vec<Box<[Box<[u8]>]>>,
    /// Type sets of `Entry::types`, sorted
    pub guards: Vec<Box<[TypeId]>>,
    /// Size of the last client response, to size the next one's buffer
    pub output_hint: std::sync::atomic::AtomicU32,
}

pub struct Var {
    pub name: Box<str>,
    /// `$name` with quotes, as a JSON key: `"name":`
    pub json_key: Box<[u8]>,
    /// The default when it's a literal boolean, for conditions
    pub default_bool: Option<bool>,
}

pub struct Class {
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

/// Any of these conditions (ids into `Program::conds`); `None` always.
pub type When = Option<Box<[u32]>>;

pub struct Request {
    pub sg: u16,
    pub sg_name: Box<str>,
    /// `{"query":"<the text>","variables":{`
    pub head: Box<[u8]>,
    /// The operation's variables the text uses
    pub vars: Box<[u16]>,
    /// Requests that have to be done first
    pub deps: Box<[u32]>,
    /// Requests waiting for this one
    pub dependents: Box<[u32]>,
    /// Size of the last body sent, to size the next one
    pub body_hint: std::sync::atomic::AtomicU32,
    pub when: When,
    /// The class `data` is read with
    pub class: u32,
    pub kind: RequestKind,
    /// Where it merges, as errors name it (`users.@.reviews`); `None` at the root
    pub affected_path: Option<Box<str>>,
    /// A mutation's root request: the root cells its fields fill. The next one only goes when
    /// these didn't make `data` null.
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
}

impl CtxReq {
    /// The text with copies for waves `0..n`
    pub fn text(&self, n: usize) -> String {
        let mut s = String::with_capacity(
            16 + n * (self.defs.len() + self.fields.len() + self.frags.len() + 8),
        );
        s.push_str("query(");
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
fn matching(s: &str, open: u8, close: u8) -> Option<usize> {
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
fn skip_string(b: &[u8], i: usize) -> usize {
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
    pub when: When,
    pub paths: Box<[Path]>,
    /// The class of the entities (and of every entity target)
    pub class: u32,
    /// Per type an entity target can have: what its representation holds
    pub reps: Box<[Rep]>,
    /// Entities already in the response the alias copies instead of asking for
    pub reuse: Option<Box<Reuse>>,
    /// @fromContext values, per path (empty when there are none): the entities are sent in
    /// one request per distinct set of values
    pub ctx: Box<[Box<[CtxVar]>]>,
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
    pub reps: Box<[Box<[RepField]>]>,
    /// The cells copied, in `Reuse::copy` order
    pub copy: Box<[u16]>,
}

pub type Path = Box<[Step]>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Step {
    /// Keep only objects whose type is in this set first (`Program::type_sets`), `NO_SET`: all
    pub on: u32,
    /// The cell of the field
    pub field: u16,
}

pub struct Rep {
    /// The entity target types it's for (sorted)
    pub types: Box<[TypeId]>,
    /// Their names
    pub names: Box<[Box<[u8]>]>,
    pub fields: Box<[RepField]>,
    /// When its entities are asked anything (its types' parts can be switched off)
    pub when: When,
    /// `"Name"` written as `__typename` instead of the object's own: the subgraph has the
    /// type as an interface object and knows only the interface. Empty: the object's own
    pub send_as: Box<[u8]>,
}

/// `... on T` fields in a key: the types and their fields
pub type OnType = (Box<[TypeId]>, Box<[RepField]>);

#[derive(Clone)]
pub struct RepField {
    /// `"name":`, as written into the representation
    pub out: Box<[u8]>,
    /// Its cell in the object read
    pub field: u16,
    /// More cells it may be in, read when `field` is missing: where the planner aliased it
    /// per type (`Plan::apart_tags`)
    pub alts: Box<[u16]>,
    /// Fields of an object value, empty for a leaf
    pub fields: Box<[RepField]>,
    /// Per type of an object value: more fields (`... on T` in a key)
    pub on: Box<[OnType]>,
    /// Write `__typename` of the object value first
    pub typename: bool,
    /// A `@requires` field: sent as `null` when it's missing or null. A key field that is
    /// leaves the entity out, the subgraph can't find it without.
    pub nullable: bool,
}

/// One object of the client response. Shared by every concrete type that ends up with the same
/// entries, so the writer gets the type from the child list.
pub struct Layout {
    pub entries: Box<[Entry]>,
    /// Slots of keys that may be written at more than one place (see `Entry::dup`)
    pub dups: u16,
}

pub const NO_DUP: u16 = u16::MAX;

pub struct Entry {
    pub key: [u8; KEY_WINDOW],
    /// Length of `,"key":`, 0 when it doesn't fit the window (then `long_key` has it). The
    /// writer writes every key with its comma and turns the first one into the `{`.
    pub key_len: u8,
    pub kind: EntryKind,
    /// List depth of the field's type
    pub depth: u8,
    /// Bit `i`: level `i` is non-null (0 the field, `depth` the items)
    pub non_null: u16,
    /// The cell in the store class, `NO_FIELD` when nothing writes it
    pub field: u16,
    /// Condition id, 0 always
    pub cond: u32,
    /// The object types it's written for (`Program::guards`), 0 every type
    pub types: u32,
    /// A key written at its first place that holds: the slot that says it's written
    pub dup: u16,
    /// `Children` index of an object, enum index of an enum
    pub child: u32,
    pub long_key: Option<Box<[u8]>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EntryKind {
    Typename,
    Scalar,
    Enum,
    Object,
}

pub struct Children {
    /// The layout, one for every concrete type
    pub layout: u32,
    /// The field's type: the value is one of its `Schema::possible_all`. `NONE` where the
    /// store keeps no objects.
    pub ty: TypeId,
}

// ---------------------------------------------------------------------------------------------

pub fn build(s: &Schema, p: &Plan, requests: &[Printed]) -> Program {
    build_inner(s, p, requests, false)
}

/// `build`, with entity aliases copying entities the response already has
/// (`traffic_shaping.entity_reuse`)
pub fn build_with_reuse(s: &Schema, p: &Plan, requests: &[Printed]) -> Program {
    build_inner(s, p, requests, true)
}

fn build_inner(s: &Schema, p: &Plan, requests: &[Printed], reuse: bool) -> Program {
    let mut b = Builder::new(s, p);
    // never in mutations: a root field may change what an earlier one returned
    b.reuse = reuse && !p.op.mutation;
    b.client_classes();
    let entity_classes = b.request_classes(requests);
    // each fetch's keys as its alias printed them, fetches in plan order
    let mut printed = vec![(0u32, 0u32); p.fetches.len()];
    for (ri, r) in requests.iter().enumerate() {
        for (ai, a) in r.aliases.iter().enumerate() {
            for &f in &a.fetches {
                printed[f as usize] = (ri as u32, ai as u32);
            }
        }
    }
    for (f, &(ri, ai)) in printed.iter().enumerate() {
        let r = &requests[ri as usize];
        b.fetch_keys(f as u32, &r.aliases[ai as usize].keys, &r.pieces);
    }
    b.finish_classes();
    let reqs = b.requests(requests, &entity_classes);
    let root_type = p.root_ty();
    let root_class = b.final_class(0);
    let root_layout = b.layout(b.root_group, root_class, root_type);
    b.put_back();
    let mut classes = std::mem::take(&mut b.classes_out);
    let mut guesses = 0;
    for c in classes.iter_mut() {
        c.guesses = guesses;
        guesses += c.keys.len() as u32 + 1;
    }
    Program {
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
    }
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
    possible: &'a [TypeId],
    /// the selection's first node and type, for its leaves when asked
    first: u32,
    ret: TypeId,
    sg: u16,
    /// range into `Positions::leaves`, once asked
    leaves: Option<(u32, u32)>,
}

/// A fetch's positions, their paths and leaves in shared lists
#[derive(Default)]
struct Positions<'a> {
    at: Vec<Position<'a>>,
    /// the fetch's own path, above every position
    segs: Vec<(&'a str, TypeId)>,
    leaves: Vec<Leaf<'a>>,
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
    classes: Vec<ClassB>,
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

/// One part of a key's places: (places mask, field definition, its types)
/// A field's definition on `t`: name, and return type mixed with list shape and nullability.
/// `None` when `t` has no such field
#[inline]
fn def_sig(s: &Schema, t: TypeId, nm: u32) -> Option<(u32, u32)> {
    if nm == s.typename {
        return Some((nm, NONE));
    }
    let f = &s.fields[s.field(t, nm)? as usize];
    Some((
        nm,
        f.ret ^ ((f.flags >> fast_qp::schema::LIST_SHIFT) as u32) << 24 ^ (f.non_null as u32) << 16,
    ))
}

/// The first place in `mask` whose condition always holds
fn first_always(mask: &[u64], kg: &[(u32, u32)], occ: &[(u32, u32, u32)]) -> Option<usize> {
    for (wi, &word) in mask.iter().enumerate() {
        let mut bits = word;
        while bits != 0 {
            let b = wi * 64 + bits.trailing_zeros() as usize;
            if occ[kg[b].1 as usize].1 == 0 {
                return Some(b);
            }
            bits &= bits - 1;
        }
    }
    None
}

/// Clears every bit of `mask` after bit `b`
fn clear_after(mask: &mut [u64], b: usize) {
    let (word, bit) = (b / 64, b % 64);
    if bit < 63 {
        mask[word] &= (1u64 << (bit + 1)) - 1;
    }
    for v in &mut mask[word + 1..] {
        *v = 0;
    }
}

/// (its place mask's first word, where the whole mask starts in `LayoutBufs::words`, field
/// definition, types)
type Part = (u64, u32, Option<(u32, u32)>, Vec<TypeId>);

/// `layout`'s buffers, one set per nesting depth (a layout builds its children's layouts
/// in the middle of its own)
#[derive(Default)]
struct LayoutBufs {
    /// (field, condition, type set) per place
    occ: Vec<(u32, u32, u32)>,
    /// entries, and (place, entry) to put them in place order
    ents: Vec<Option<Entry>>,
    placed: Vec<(u32, u32)>,
    places: Vec<usize>,
    sub: Vec<(u32, u32)>,
    /// (key, place) pairs
    by_key: Vec<(u32, u32)>,
    parts: Vec<Part>,
    /// the parts' place masks, one bit per place of the key, 64 places a word
    words: Vec<u64>,
}

thread_local! {
    // keeps the biggest build's capacity per thread: memory traded for build time
    static SCRATCH: std::cell::Cell<Option<Box<Scratch>>> = const { std::cell::Cell::new(None) };
}

struct ClassB {
    /// union-find parent (itself for a root)
    parent: u32,
    /// (key, child class or NO_CLASS), in the order seen
    kids: Vec<(u32, u32)>,
    /// (key, alias) of fields the planner aliased per type, see `PKind::Typed`
    aliases: Vec<(u32, u32)>,
}

struct Builder<'a, 's, 'o> {
    s: &'a Schema<'s>,
    p: &'a Plan<'s, 'o>,
    op: &'a Op<'o>,
    /// response key names, by key id
    key_names: Vec<std::borrow::Cow<'a, str>>,
    key_ids: FxMap<std::borrow::Cow<'a, str>, u32>,
    classes: Vec<ClassB>,
    set_lists: FxMap<Vec<u32>, u32>,
    /// class of each path node, NO_CLASS until asked
    path_class: Vec<u32>,
    walked: FxMap<(u32, u32), ()>,
    /// final class id of each root class
    final_ids: Vec<u32>,
    classes_out: Vec<Class>,
    vars: Vec<Var>,
    conds: Vec<Box<[(u16, bool)]>>,
    cond_ids: FxMap<Vec<(u16, bool)>, u32>,
    groups: FxMap<Vec<(u32, u32)>, u32>,
    group_list: Vec<Vec<(u32, u32)>>,
    /// per selection set, the first set written the same way (`canon`)
    canon_sets: Vec<u32>,
    canon_ids: FxMap<u32, u32>,
    root_group: u32,
    layouts: Vec<Layout>,
    /// layouts by (group, class, field type): one per place in the response, shared by every
    /// concrete type there
    layout_ids: FxMap<(u32, u32, TypeId), u32>,
    /// the field type of the layout being built
    pos_ret: TypeId,
    /// type sets entries are kept to (`Entry::types`), 0 for none
    guards: Vec<Box<[TypeId]>>,
    guard_ids: FxMap<Box<[TypeId]>, u32>,
    /// the object types of the layout being built
    pos_types: &'a [TypeId],
    /// `narrow`'s answers by (field type, type set, type condition)
    narrowed: FxMap<(TypeId, u32, TypeId), Option<u32>>,
    /// Some escaped field is asked for only on some object types (`Plan::unit_objs`): reps
    /// may need splitting per object type
    objs_narrowed: bool,
    masks: Vec<u64>,
    /// child lists by (group, class, field type)
    children_ids: FxMap<(u32, u32, TypeId), u32>,
    /// type of each type condition, by where it starts in the text
    cond_types: FxMap<u32, TypeId>,
    /// per key id, a scratch index while one class groups its keys, else u32::MAX
    key_slot: Vec<u32>,
    /// boxed: taking one and putting it back moves a pointer, not seven vectors
    #[allow(clippy::vec_box)]
    layout_bufs: Vec<Box<LayoutBufs>>,
    children: Vec<Children>,
    enums: Vec<Box<[Box<[u8]>]>>,
    enum_ids: FxMap<TypeId, u32>,
    type_sets: Vec<Box<[Box<[u8]>]>>,
    type_set_ids: FxMap<TypeId, u32>,
    reuse: bool,
    /// per fetch, the object positions it fills (entity reuse), found when first asked
    positions: Vec<Option<Positions<'a>>>,
    /// per path node, its store step and the class under it, found once
    path_steps: Vec<Option<(Step, u32)>>,
    /// per final class, (key id, field) sorted by key id
    class_kids: Vec<Box<[(u32, u16)]>>,
    named: Vec<u32>,
    chain: Vec<u32>,
    /// `replay_keys`' class stack
    key_stack: Vec<u32>,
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
                }
            })
            .collect();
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
            positions: Vec::new(),
            path_steps: sc.path_steps,
            class_kids: sc.class_kids,
            named: sc.named,
            chain: sc.chain,
            key_stack: sc.key_stack,
        };
        b.cond_ids.insert(Vec::new(), 0);
        // the op's keys first, so an op key id is its key id here too
        // borrowed: no copy of the names
        for &name in &op.keys.names {
            b.new_key(std::borrow::Cow::Borrowed(name));
        }
        b.root_group = b.group(&[(op.root, 0)]);
        b
    }

    fn key(&mut self, name: &str) -> u32 {
        if let Some(&k) = self.key_ids.get(name) {
            return k;
        }
        self.new_key(std::borrow::Cow::Owned(name.to_string()))
    }

    fn new_key(&mut self, name: std::borrow::Cow<'a, str>) -> u32 {
        let k = self.key_names.len() as u32;
        self.key_names.push(name.clone());
        self.key_ids.insert(name, k);
        k
    }

    // ---- store classes ----------------------------------------------------------------------

    fn new_class(&mut self) -> u32 {
        let id = self.classes.len() as u32;
        self.classes.push(ClassB {
            parent: id,
            kids: Vec::new(),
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
            let kids = std::mem::take(&mut self.classes[b as usize].kids);
            for (k, cb) in kids {
                match self.classes[a as usize]
                    .kids
                    .iter()
                    .position(|&(ka, _)| ka == k)
                {
                    Some(i) => {
                        let ca = self.classes[a as usize].kids[i].1;
                        match (ca == NO_CLASS, cb == NO_CLASS) {
                            (false, false) => work.push((ca, cb)),
                            (true, false) => self.classes[a as usize].kids[i].1 = cb,
                            _ => {}
                        }
                    }
                    None => self.classes[a as usize].kids.push((k, cb)),
                }
            }
        }
    }

    /// The child class of `c` at key `k`, made when there's none. `object`: the value is an
    /// object (a leaf kid becomes one).
    fn kid(&mut self, c: u32, k: u32, object: bool) -> u32 {
        let c = self.find(c);
        if let Some(i) = self.classes[c as usize]
            .kids
            .iter()
            .position(|&(ka, _)| ka == k)
        {
            let child = self.classes[c as usize].kids[i].1;
            if child != NO_CLASS || !object {
                return child;
            }
            let n = self.new_class();
            self.classes[c as usize].kids[i].1 = n;
            return n;
        }
        let child = if object { self.new_class() } else { NO_CLASS };
        self.classes[c as usize].kids.push((k, child));
        child
    }

    /// Classes from the client's selections: the root class holds the root set, a key's child
    /// class every sub-selection of the fields with that key, fragments included.
    fn client_classes(&mut self) {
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
                if child_sets.is_empty() {
                    self.classes[c as usize].kids.push((k, NO_CLASS));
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
                self.classes[c as usize].kids.push((k, child));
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
            self.key(self.p.key_name(key))
        } else {
            key
        };
        let c = self.kid(pc, k, true);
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
                    let kid = self.kid(cur, k, true);
                    stack.push(cur);
                    cur = self.find(kid);
                }
                KeyStep::Leaf(n) => {
                    let k = self.node_key(n);
                    self.note_alias(cur, n, k);
                    self.kid(cur, k, false);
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
        let PKind::Typed(_, t) = self.p.nodes[n as usize].kind else {
            return;
        };
        let alias = self.key(&typed_alias(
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
            PKind::Field(fid) | PKind::Typed(fid, _) => op.fields[fid as usize].key,
            PKind::Added(nm) => self.key(s.names.name(nm)),
            PKind::Req(i) => {
                let (nm, args, tag) = &p.reqf[i as usize];
                self.key(&req_alias(s.names.name(*nm), args, *tag))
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
        let typename = self.key("__typename");
        for c in 0..n as u32 {
            if self.find(c) != c {
                continue;
            }
            let kids = std::mem::take(&mut self.classes[c as usize].kids);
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
            self.classes[c as usize].kids = kids;
            self.classes_out.push(Class {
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
            .map(|&f| p.nodes[p.fetches[f as usize].root as usize].first)
            .collect();
        while let Some(n) = stack.pop() {
            if n == NONE {
                continue;
            }
            let node = &p.nodes[n as usize];
            stack.push(node.next);
            let PKind::Field(fid) = node.kind else {
                // `@include` / `@skip` wrappers hold fields too
                stack.push(node.first);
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
    /// response. ponytail: leaf fields only, one representation type, no conditional selections
    /// on the way; anything else asks the subgraph as before.
    fn reuse(
        &mut self,
        fetches: &[u32],
        class: u32,
        reps: &[Rep],
        from: &[u32],
    ) -> Option<Box<Reuse>> {
        let (p, s) = (self.p, self.s);
        if reps.len() != 1 || from.is_empty() {
            return None;
        }
        let mut wanted: Vec<Leaf<'a>> = Vec::new();
        let mut nodes = Vec::new();
        for &f in fetches {
            nodes.clear();
            let first = p.nodes[p.fetches[f as usize].root as usize].first;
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
        for q in &rep.reqs {
            let sel = &s.requires[&(*q, fetch.sg)];
            if !flat(sel) {
                return None;
            }
            rep_keys.extend(sel.fields.iter().map(|(n, _)| s.names.name(*n)));
        }
        let types = &reps[0].types;
        let mut found: Vec<Box<[(&'a str, TypeId)]>> = Vec::new();
        for &f in from {
            self.positions_of(f);
            // taken out while its leaves fill in, put back below
            let Some(mut positions) = self.positions[f as usize].take() else {
                continue;
            };
            for i in 0..positions.at.len() {
                let at = &positions.at[i];
                if !types.iter().all(|t| at.possible.contains(t)) {
                    continue;
                }
                let (start, end) = match at.leaves {
                    Some(r) => r,
                    None => {
                        let (first, ret, sg) = (at.first, at.ret, at.sg);
                        nodes.clear();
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
                let leaves = &positions.leaves[start as usize..end as usize];
                let holds = wanted.iter().all(|w| {
                    leaves
                        .iter()
                        .any(|l| l.owned && l.key == w.key && l.name == w.name && l.args == w.args)
                }) && rep_keys.iter().all(|k| {
                    *k == "__typename" || leaves.iter().any(|l| l.key == *k && l.args.is_empty())
                });
                if holds {
                    found.push(positions.path(i));
                }
            }
            self.positions[f as usize] = Some(positions);
        }
        let mut sources = Vec::new();
        for segs in found {
            let Some((path, c)) = self.path_of(&segs) else {
                continue;
            };
            let keys = &self.classes_out[c as usize].keys;
            let src_copy: Vec<u16> = wanted.iter().map(|w| Key::index_in(keys, w.key)).collect();
            if src_copy.contains(&NO_FIELD) {
                continue;
            }
            let typename = self.classes_out[c as usize].typename;
            let src_reps = self.reps(fetches, c);
            if src_reps.len() != 1
                || src_reps[0]
                    .fields
                    .iter()
                    .any(|f| f.field == NO_FIELD || !f.alts.is_empty())
            {
                continue;
            }
            sources.push(ReuseSource {
                path,
                typename,
                reps: src_reps.into_iter().map(|r| r.fields).collect(),
                copy: src_copy.into(),
            });
        }
        if sources.is_empty() {
            return None;
        }
        Some(Box::new(Reuse {
            copy: copy.into(),
            sources: sources.into(),
        }))
    }

    /// The object positions fetch `f` fills, found once
    fn positions_of(&mut self, f: u32) {
        if self.positions.len() <= f as usize {
            self.positions.resize_with(self.p.fetches.len(), || None);
        }
        if self.positions[f as usize].is_some() {
            return;
        }
        let p = self.p;
        let x = &p.fetches[f as usize];
        let ty = if x.parent == NONE { p.root_ty() } else { NONE };
        let mut out = Positions::default();
        out.segs.extend(
            p.paths
                .segments(x.path)
                .into_iter()
                .map(|(k, _, on)| (p.key_name(k), on)),
        );
        self.find_positions(
            p.nodes[x.root as usize].first,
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
                PKind::On(_) => self.children_through_on(node.first, strict, out)?,
                // a selection planned once, printed as a fragment
                PKind::Unit(root, _) | PKind::Shared(root, _) => {
                    self.children_through_on(p.nodes[root as usize].first, strict, out)?
                }
                // a fragment's body, planned once per subgraph
                PKind::Spread(variant, _) => {
                    let root = p.variants[variant as usize].root;
                    self.children_through_on(p.nodes[root as usize].first, strict, out)?
                }
                PKind::Field(_) | PKind::Added(_) => out.push(n),
                _ if strict => return None,
                _ => {}
            }
            n = node.next;
        }
        Some(())
    }

    /// A leaf field node: its key, schema name and arguments as written, and whether `sg`
    /// resolves it on `ty` itself (not through `@provides`). `None` for an object.
    fn leaf(&self, n: u32, ty: TypeId, sg: u16) -> Option<Leaf<'a>> {
        let (p, s, op) = (self.p, self.s, self.op);
        let node = &p.nodes[n as usize];
        if node.first != NONE {
            return None;
        }
        let owned = |name: u32| ty != NONE && s.field(ty, name).is_some_and(|f| s.owns(f, sg));
        match node.kind {
            PKind::Field(fid) => {
                let f = &op.fields[fid as usize];
                Some(Leaf {
                    key: op.keys.name(f.key),
                    name: f.name,
                    args: &op.src[f.args.0 as usize..f.args.1 as usize],
                    owned: owned(f.name),
                })
            }
            PKind::Added(nm) => Some(Leaf {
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
                PKind::On(t) => self.find_positions(node.first, t, t, sg, parent, out),
                PKind::Unit(root, _) | PKind::Shared(root, _) => {
                    let first = p.nodes[root as usize].first;
                    self.find_positions(first, ty, on, sg, parent, out);
                }
                PKind::Spread(variant, _) => {
                    let first = p.nodes[p.variants[variant as usize].root as usize].first;
                    self.find_positions(first, ty, on, sg, parent, out);
                }
                PKind::Field(fid) if node.first != NONE && ty != NONE => {
                    let f = &op.fields[fid as usize];
                    if let Some(fd) = s.field(ty, f.name) {
                        let ret = s.fields[fd as usize].ret;
                        // objects without leaves never match: no need to skip them here
                        let at = out.at.len() as u32;
                        out.at.push(Position {
                            parent,
                            seg: (op.keys.name(f.key), on),
                            possible: s.possible_all(ret),
                            first: node.first,
                            ret,
                            sg,
                            leaves: None,
                        });
                        self.find_positions(node.first, ret, NONE, sg, at, out);
                    }
                }
                _ => {}
            }
            n = node.next;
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
    fn field_of(&self, class: u32, k: u32) -> u16 {
        let kids = &self.class_kids[class as usize];
        kids.binary_search_by_key(&k, |e| e.0)
            .map_or(NO_FIELD, |i| kids[i].1)
    }

    fn final_class(&mut self, c: u32) -> u32 {
        let r = self.find(c);
        self.final_ids[r as usize]
    }

    // ---- requests ---------------------------------------------------------------------------

    fn requests(&mut self, requests: &[Printed], entity_classes: &[Vec<u32>]) -> Vec<Request> {
        let p = self.p;
        let mut owner = vec![0u32; p.fetches.len()];
        for (i, r) in requests.iter().enumerate() {
            for &f in r.aliases.iter().flat_map(|a| &a.fetches) {
                owner[f as usize] = i as u32;
            }
        }
        let mut out = Vec::with_capacity(requests.len());
        // per request, the requests it waits for, directly or through others
        let mut closures: Vec<Vec<bool>> = Vec::with_capacity(requests.len());
        for (i, r) in requests.iter().enumerate() {
            let first = &p.fetches[r.aliases[0].fetches[0] as usize];
            let mut deps: Vec<u32> = Vec::new();
            for &f in r.aliases.iter().flat_map(|a| &a.fetches) {
                let x = &p.fetches[f as usize];
                for &d in std::iter::once(&x.parent).chain(&x.deps) {
                    if d == NONE || owner[d as usize] == i as u32 {
                        continue;
                    }
                    if !deps.contains(&owner[d as usize]) {
                        deps.push(owner[d as usize]);
                    }
                }
            }
            let at_root = !r.entity && !first.query;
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
            let root_cells = if at_root && p.op.mutation {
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
                // what the request's dependencies fetch, the same for every alias
                let sources: Vec<u32> = if self.reuse {
                    (0..p.fetches.len() as u32)
                        .filter(|&f| closure[owner[f as usize] as usize])
                        .collect()
                } else {
                    Vec::new()
                };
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
                        self.reuse(&alias.fetches, class, &reps, &sources)
                    } else {
                        None
                    };
                    data_keys.push(Key::new(&name, class, data_keys.len()));
                    let ctx = self.ctx_vars(&alias.fetches);
                    aliases.push(Alias {
                        ctx,
                        reuse,
                        var_key: var_key.as_slice().into(),
                        field: a as u16,
                        when: self.when(&alias.fetches),
                        paths: paths.into(),
                        class,
                        reps: reps.into(),
                    });
                }
                ctx = self.ctx_req(&r.text, &aliases, &data_keys);
                // `data` of an entity request: one key per alias
                let class = self.classes_out.len() as u32;
                self.classes_out.push(Class {
                    keys: data_keys.into(),
                    typename: NO_FIELD,
                    guesses: 0,
                });
                (None, class, RequestKind::Entities(aliases.into()))
            };
            let affected_path = (!at_root).then(|| self.affected_path(first.path));
            out.push(Request {
                affected_path,
                root_cells,
                dependents: Box::new([]),
                body_hint: Default::default(),
                sg: r.sg,
                sg_name: self.s.sg_names[r.sg as usize].into(),
                head: head.into(),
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
        self.classes_out.push(Class {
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
            class,
            shared: shared.into(),
            defs: defs.into(),
            fields: fields.into(),
            frags: frags.into(),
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
    fn when(&mut self, fetches: &[u32]) -> When {
        let p = self.p;
        self.when_of(fetches.iter().map(|&f| p.fetches[f as usize].root))
    }

    /// When entities of `types` are asked anything: the `... on T` parts of the fetches
    /// that match them.
    fn rep_when(&mut self, fetches: &[u32], types: &[TypeId]) -> When {
        let parts = self.rep_parts(fetches, types)?;
        self.when_of(parts)
    }

    /// `rep_when` for entities of one object type: escaped fields asked for only on other
    /// object types don't count.
    fn obj_when(&mut self, fetches: &[u32], obj: TypeId) -> When {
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
                let PKind::On(t) = p.nodes[c as usize].kind else {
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

    fn when_of(&mut self, nodes: impl IntoIterator<Item = u32>) -> When {
        let w = cond::any_of(self.p, nodes);
        self.when_from(w)
    }

    fn when_from(&mut self, w: cond::RunsWhen) -> When {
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
    fn and(&mut self, a: u32, b: u32) -> u32 {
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

    /// The condition of the `@include`/`@skip` in `dirs`.
    fn dirs(&mut self, dirs: Span) -> u32 {
        if dirs.0 == dirs.1 {
            return 0;
        }
        let text = self.op.text(dirs);
        if !text.contains("@include") && !text.contains("@skip") {
            return 0;
        }
        let mut atoms = Vec::new();
        for part in text.split('@').skip(1) {
            let include = part.starts_with("include");
            if !include && !part.starts_with("skip") {
                continue;
            }
            let Some(at) = part.find("if") else { continue };
            let Some(rest) = part[at + 2..].trim_start().strip_prefix(':') else {
                continue;
            };
            let rest = rest.trim_start();
            if let Some(var) = rest.strip_prefix('$') {
                let end = var
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(var.len());
                let id = self.var_id(&var[..end]);
                atoms.push((id, include));
            } else if rest.starts_with("true") != include {
                return NEVER;
            }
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
    fn reps(&mut self, fetches: &[u32], class: u32) -> Vec<Rep> {
        let (p, s) = (self.p, self.s);
        let mut out: Vec<Rep> = Vec::new();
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
                for q in &r.reqs {
                    let sel = &s.requires[&(*q, x.sg)];
                    self.rep_fields(sel, class, true, &mut fields);
                }
                let when = self.rep_when(fetches, &types);
                let send_as = if s.is_iobj(r.ty, x.sg) {
                    quoted(s.type_name(r.ty))
                } else {
                    Box::default()
                };
                let Some(groups) = self.split_by_when(fetches, &types, &when) else {
                    out.push(Rep {
                        names: types.iter().map(|&t| quoted(s.type_name(t))).collect(),
                        types: types.into(),
                        fields: fields.into(),
                        when,
                        send_as,
                    });
                    continue;
                };
                let fields: Box<[RepField]> = fields.into();
                for (types, when) in groups {
                    out.push(Rep {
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
        when: &When,
    ) -> Option<Vec<(Vec<TypeId>, When)>> {
        if !self.objs_narrowed || when.is_none() {
            return None;
        }
        let s = self.s;
        let mut groups: Vec<(Vec<TypeId>, When)> = Vec::new();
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

    fn rep_fields(&mut self, sel: &KeySel, class: u32, nullable: bool, out: &mut Vec<RepField>) {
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
                .position(|f| f.out.as_ref() == out_key.as_slice())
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
            out.push(RepField {
                out: out_key.into(),
                field,
                alts: alts.into(),
                fields: fields.into(),
                on: on.into(),
                typename: !sub.on.is_empty(),
                nullable,
            });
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

    // ---- client layouts ---------------------------------------------------------------------

    /// `g` deduped already. Sets as written, not where: a selection repeated in the document
    /// shares its layouts.
    fn group(&mut self, g: &[(u32, u32)]) -> u32 {
        let g: Vec<(u32, u32)> = g.iter().map(|&(set, c)| (self.canon(set), c)).collect();
        if let Some(&id) = self.groups.get(&g) {
            return id;
        }
        let id = self.group_list.len() as u32;
        self.groups.insert(g.clone(), id);
        self.group_list.push(g);
        id
    }

    /// The first set with the same selections as `set`: same fields (with their whole
    /// sub-selections), fragments and conditions
    fn canon(&mut self, set: u32) -> u32 {
        let known = self.canon_sets[set as usize];
        if known != NONE {
            return known;
        }
        // the parser's content id: same fields, fragments and conditions as written
        let sig = self.op.set_sig[set as usize];
        let c = *self.canon_ids.entry(sig).or_insert(set);
        self.canon_sets[set as usize] = c;
        c
    }

    /// The type set `t` (a type condition) leaves of `tset`, `None` when it leaves nothing
    fn narrow(&mut self, tset: u32, cond: Span) -> Option<u32> {
        let t = self.cond_type(cond);
        if t == NONE {
            return None;
        }
        let ret = self.pos_ret;
        if let Some(&n) = self.narrowed.get(&(ret, tset, t)) {
            return n;
        }
        let n = self.narrow_new(tset, t);
        self.narrowed.insert((ret, tset, t), n);
        n
    }

    fn narrow_new(&mut self, tset: u32, t: TypeId) -> Option<u32> {
        let base: &[TypeId] = if tset == 0 {
            self.pos_types
        } else {
            &self.guards[tset as usize]
        };
        // both sorted: walk the shorter, look each up in the longer
        let objs = self.s.possible_all(t);
        let (short, long) = if objs.len() < base.len() {
            (objs, base)
        } else {
            (base, objs)
        };
        let kept: Box<[TypeId]> = short
            .iter()
            .copied()
            .filter(|o| long.binary_search(o).is_ok())
            .collect();
        if kept.len() == base.len() {
            return Some(tset);
        }
        if kept.is_empty() {
            return None;
        }
        Some(self.guard(kept))
    }

    fn guard(&mut self, types: Box<[TypeId]>) -> u32 {
        if let Some(&id) = self.guard_ids.get(&types) {
            return id;
        }
        let id = self.guards.len() as u32;
        self.guards.push(types.clone());
        self.guard_ids.insert(types, id);
        id
    }

    /// The fields of `group`, in document order: (field, condition, type set).
    fn collect(&mut self, set: u32, cond: u32, tset: u32, out: &mut Vec<(u32, u32, u32)>) {
        let op = self.op;
        for &sel in op.set(set) {
            match sel {
                Sel::Field(fid) => {
                    let c = self.dirs(op.fields[fid as usize].dirs);
                    let c = self.and(cond, c);
                    if c != NEVER {
                        out.push((fid, c, tset));
                    }
                }
                Sel::Inline(i) => {
                    let inl = &op.inlines[i as usize];
                    let ts = match inl.cond {
                        Some(tc) => match self.narrow(tset, tc) {
                            Some(ts) => ts,
                            None => continue,
                        },
                        None => tset,
                    };
                    let c = self.dirs(inl.dirs);
                    let c = self.and(cond, c);
                    if c != NEVER {
                        self.collect(inl.set, c, ts, out);
                    }
                }
                Sel::Spread(sp) => {
                    let spread = &op.spreads[sp as usize];
                    let frag = &op.frags[spread.frag as usize];
                    let Some(ts) = self.narrow(tset, frag.cond) else {
                        continue;
                    };
                    let c = self.dirs(spread.dirs);
                    let c = self.and(cond, c);
                    if c != NEVER {
                        self.collect(frag.set, c, ts, out);
                    }
                }
            }
        }
    }

    fn cond_type(&mut self, cond: Span) -> TypeId {
        if let Some(&t) = self.cond_types.get(&cond.0) {
            return t;
        }
        let t = self.s.type_by_name(self.op.text(cond)).unwrap_or(NONE);
        self.cond_types.insert(cond.0, t);
        t
    }

    /// The client layout of `group` read from objects of `class` at a field of type `ret`: one
    /// for every concrete type there. Entries that only some types get are kept to them.
    fn layout(&mut self, group: u32, class: u32, ret: TypeId) -> u32 {
        if let Some(&id) = self.layout_ids.get(&(group, class, ret)) {
            return id;
        }
        let op = self.op;
        let s = self.s;
        let types = s.possible_all(ret);
        let saved_types = std::mem::replace(&mut self.pos_types, types);
        let saved_ret = std::mem::replace(&mut self.pos_ret, ret);
        let mut lb = self.layout_bufs.pop().unwrap_or_default();
        let LayoutBufs {
            occ,
            ents,
            placed,
            places,
            sub,
            by_key,
            parts,
            words,
        } = &mut *lb;
        occ.clear();
        for i in 0..self.group_list[group as usize].len() {
            let (set, cond) = self.group_list[group as usize][i];
            self.collect(set, cond, 0, occ);
        }
        let id = self.layouts.len() as u32;
        self.layout_ids.insert((group, class, ret), id);
        self.layouts.push(Layout {
            entries: Box::new([]),
            dups: 0,
        });
        ents.clear();
        placed.clear();
        // each key once, with all its places in document order: (key, place) sorted. Entries
        // are put back in place order at the end, so the keys' order here doesn't matter.
        by_key.clear();
        by_key.extend(
            occ.iter()
                .enumerate()
                .map(|(i, o)| (op.fields[o.0 as usize].key, i as u32)),
        );
        by_key.sort_unstable();
        // an abstract type nothing implements: no object can show up, so nothing to write
        if self.pos_types.is_empty() {
            by_key.clear();
        }
        let mut dups = 0u16;
        let mut g = 0;
        // per key: groups of types that get the same places and the same field definition
        while g < by_key.len() {
            let k = by_key[g].0;
            let end = g + by_key[g..].iter().take_while(|e| e.0 == k).count();
            let kg = &by_key[g..end];
            g = end;
            let name = op.keys.name(k);
            let fname = op.fields[occ[kg[0].1 as usize].0 as usize].name;
            let sc = self.field_of(class, k);
            let child_class = if sc == NO_FIELD {
                NO_CLASS
            } else {
                self.classes_out[class as usize].keys[sc as usize].child
            };
            parts.clear();
            words.clear();
            // place masks are `w` words long
            let w = kg.len().div_ceil(64);
            let guarded = kg.iter().any(|e| occ[e.1 as usize].2 != 0);
            // one key may be different fields on different types (`... on A { v: a } ... on B
            // { v: b }`)
            let one_name = kg
                .iter()
                .all(|e| op.fields[occ[e.1 as usize].0 as usize].name == fname);
            // same definition on every type: the field is the type's own (an object type),
            // or the schema says every implementation agrees
            let same_def = one_name
                && (fname == s.typename
                    || self.pos_types.len() == 1
                    || s.field(ret, fname).is_some_and(|f| {
                        s.fields[f as usize].flags & fast_qp::schema::F_SAME != 0
                    }));
            if !guarded && same_def {
                parts.push((u64::MAX, 0, None, Vec::new()));
                words.resize(w, u64::MAX);
            } else if w == 1 {
                // places per type: every type gets the unguarded ones, the guarded ones only
                // their types
                let n = self.pos_types.len();
                let mut masks = std::mem::take(&mut self.masks);
                masks.clear();
                let mut all = 0u64;
                for (b, e) in kg.iter().enumerate() {
                    if occ[e.1 as usize].2 == 0 {
                        all |= 1 << b;
                    }
                }
                masks.resize(n, all);
                // the types a guarded place names; without unguarded places, the only ones
                // that get any
                let mut named = std::mem::take(&mut self.named);
                named.clear();
                for (b, e) in kg.iter().enumerate() {
                    let ts = occ[e.1 as usize].2;
                    if ts == 0 {
                        continue;
                    }
                    for &t in self.guards[ts as usize].iter() {
                        if let Ok(x) = self.pos_types.binary_search(&t) {
                            if masks[x] == 0 {
                                named.push(x as u32);
                            }
                            masks[x] |= 1 << b;
                        }
                    }
                }
                if all == 0 {
                    named.sort_unstable();
                } else {
                    named.clear();
                    named.extend(0..n as u32);
                }
                for &x in named.iter() {
                    let x = x as usize;
                    let mask = masks[x];
                    let t = self.pos_types[x];
                    let dsig = if same_def {
                        None
                    } else {
                        let first = kg[mask.trailing_zeros() as usize].1 as usize;
                        // same definition = same name, return type, list shape and nullability
                        let Some(d) = def_sig(s, t, op.fields[occ[first].0 as usize].name) else {
                            continue;
                        };
                        Some(d)
                    };
                    match parts.iter_mut().find(|p| p.0 == mask && p.2 == dsig) {
                        Some(p) => p.3.push(t),
                        None => parts.push((mask, 0, dsig, vec![t])),
                    }
                }
                self.masks = masks;
                self.named = named;
            } else {
                // more than 64 places: the same, with masks of `w` words
                let n = self.pos_types.len();
                let mut masks = std::mem::take(&mut self.masks);
                masks.clear();
                masks.resize(w, 0);
                for (b, e) in kg.iter().enumerate() {
                    if occ[e.1 as usize].2 == 0 {
                        masks[b / 64] |= 1 << (b % 64);
                    }
                }
                let any_all = masks.iter().any(|&v| v != 0);
                for _ in 1..n {
                    masks.extend_from_within(0..w);
                }
                // the types a guarded place names; without unguarded places, the only ones
                // that get any
                let mut named = std::mem::take(&mut self.named);
                named.clear();
                for (b, e) in kg.iter().enumerate() {
                    let ts = occ[e.1 as usize].2;
                    if ts == 0 {
                        continue;
                    }
                    for &t in self.guards[ts as usize].iter() {
                        if let Ok(x) = self.pos_types.binary_search(&t) {
                            let m = &mut masks[x * w..x * w + w];
                            if m.iter().all(|&v| v == 0) {
                                named.push(x as u32);
                            }
                            m[b / 64] |= 1 << (b % 64);
                        }
                    }
                }
                // a leaf is only written up to its first place that always holds, later places
                // change nothing: dropping them lets the types that write the same entries
                // share one part
                let leaf = kg.iter().all(|e| {
                    op.set(op.fields[occ[e.1 as usize].0 as usize].set)
                        .is_empty()
                });
                if leaf {
                    for x in 0..n {
                        let m = &mut masks[x * w..x * w + w];
                        if let Some(b) = first_always(m, kg, occ) {
                            clear_after(m, b);
                        }
                    }
                }
                if !any_all {
                    named.sort_unstable();
                } else {
                    named.clear();
                    named.extend(0..n as u32);
                }
                for &x in named.iter() {
                    let x = x as usize;
                    let mask = &masks[x * w..x * w + w];
                    let t = self.pos_types[x];
                    let dsig = if same_def {
                        None
                    } else {
                        let at = mask.iter().position(|&v| v != 0).unwrap_or(0);
                        let first = kg[at * 64 + mask[at].trailing_zeros() as usize].1 as usize;
                        // same definition = same name, return type, list shape and nullability
                        let Some(d) = def_sig(s, t, op.fields[occ[first].0 as usize].name) else {
                            continue;
                        };
                        Some(d)
                    };
                    let found = parts
                        .iter_mut()
                        .find(|p| p.2 == dsig && words[p.1 as usize..p.1 as usize + w] == *mask);
                    match found {
                        Some(p) => p.3.push(t),
                        None => {
                            parts.push((mask[0], words.len() as u32, dsig, vec![t]));
                            words.extend_from_slice(mask);
                        }
                    }
                }
                self.masks = masks;
                self.named = named;
            }
            let mut key_dup = NO_DUP;
            for (first_word, at, _, types) in parts.iter() {
                let mask = if w == 1 {
                    std::slice::from_ref(first_word)
                } else {
                    &words[*at as usize..*at as usize + w]
                };
                let (guard, rep) = if types.is_empty() || types.len() == self.pos_types.len() {
                    (0, self.pos_types[0])
                } else {
                    let t = types.clone().into_boxed_slice();
                    let rep = t[0];
                    (self.guard(t), rep)
                };
                places.clear();
                for (wi, &word) in mask.iter().enumerate() {
                    let mut bits = word;
                    while bits != 0 {
                        let b = wi * 64 + bits.trailing_zeros() as usize;
                        if b >= kg.len() {
                            break;
                        }
                        places.push(kg[b].1 as usize);
                        bits &= bits - 1;
                    }
                }
                let f = &op.fields[occ[places[0]].0 as usize];
                // the sub-selections of every place, each under its own condition
                sub.clear();
                sub.extend(
                    places
                        .iter()
                        .map(|&i| (op.fields[occ[i].0 as usize].set, occ[i].1))
                        .filter(|&(set, _)| !op.set(set).is_empty()),
                );
                sub.dedup();
                // a key whose first place may not hold is written at each place until one that
                // always does, at the first that holds
                let written = places
                    .iter()
                    .position(|&i| occ[i].1 == 0)
                    .map_or(usize::MAX, |p| p + 1);
                let dup = if written > 1 && places.len() > 1 {
                    if key_dup == NO_DUP {
                        dups += 1;
                        key_dup = dups - 1;
                    }
                    key_dup
                } else {
                    NO_DUP
                };
                let Some(template) = self.entry(rep, f.name, name, sc, child_class, sub) else {
                    continue;
                };
                for &i in places.iter().take(written) {
                    let mut e = template.clone_entry();
                    e.cond = occ[i].1;
                    e.types = guard;
                    e.dup = dup;
                    placed.push((i as u32, ents.len() as u32));
                    ents.push(Some(e));
                }
            }
        }
        placed.sort_unstable();
        let l = &mut self.layouts[id as usize];
        l.entries = placed
            .iter()
            .map(|&(_, x)| ents[x as usize].take().unwrap())
            .collect();
        l.dups = dups;
        self.layout_bufs.push(lb);
        self.pos_types = saved_types;
        self.pos_ret = saved_ret;
        id
    }

    /// The entry of a field `name` of `ty` with response key `key`, `None` for a field the
    /// schema doesn't have.
    fn entry(
        &mut self,
        ty: TypeId,
        name: u32,
        key: &str,
        field: u16,
        child_class: u32,
        sub: &[(u32, u32)],
    ) -> Option<Entry> {
        let s = self.s;
        let (mut window, key_len, long_key) = key_window(key);
        let _ = &mut window;
        let base = Entry {
            key: window,
            key_len,
            kind: EntryKind::Typename,
            depth: 0,
            non_null: 1,
            field,
            cond: 0,
            types: 0,
            dup: NO_DUP,
            child: 0,
            long_key,
        };
        if name == s.typename {
            return Some(base);
        }
        let fd = &s.fields[s.field(ty, name)? as usize];
        let depth = fd.flags >> fast_qp::schema::LIST_SHIFT;
        let ret = fd.ret;
        let mut e = Entry {
            depth,
            non_null: fd.non_null,
            ..base
        };
        match s.ty(ret).kind {
            Kind::Object | Kind::Interface | Kind::Union => {
                e.kind = EntryKind::Object;
                let group = self.group(sub);
                if let Some(&idx) = self.children_ids.get(&(group, child_class, ret)) {
                    e.child = idx;
                    return Some(e);
                }
                let idx = self.children.len() as u32;
                self.children_ids.insert((group, child_class, ret), idx);
                self.children.push(Children {
                    layout: 0,
                    ty: NONE,
                });
                if child_class != NO_CLASS {
                    let layout = self.layout(group, child_class, ret);
                    self.children[idx as usize] = Children { layout, ty: ret };
                }
                e.child = idx;
            }
            Kind::Other => match s.enums.get(&ret) {
                Some(values) => {
                    e.kind = EntryKind::Enum;
                    e.child = match self.enum_ids.get(&ret) {
                        Some(&i) => i,
                        None => {
                            let i = self.enums.len() as u32;
                            self.enums.push(values.iter().map(|v| quoted(v)).collect());
                            self.enum_ids.insert(ret, i);
                            i
                        }
                    };
                }
                None => e.kind = EntryKind::Scalar,
            },
        }
        Some(e)
    }
}

impl Entry {
    fn clone_entry(&self) -> Entry {
        Entry {
            key: self.key,
            key_len: self.key_len,
            kind: self.kind,
            depth: self.depth,
            non_null: self.non_null,
            field: self.field,
            cond: self.cond,
            types: self.types,
            dup: self.dup,
            child: self.child,
            long_key: self.long_key.clone(),
        }
    }
}

fn map<K, V>(n: usize) -> FxMap<K, V> {
    FxMap::with_capacity_and_hasher(n, Default::default())
}

/// Whether object type `o` is in `possible` (sorted by type)
/// `"name"`: type names and enum values are compared with the raw JSON string, quotes and all
fn quoted(name: &str) -> Box<[u8]> {
    let mut q = Vec::with_capacity(name.len() + 2);
    q.push(b'"');
    q.extend_from_slice(name.as_bytes());
    q.push(b'"');
    q.into()
}

fn key_window(key: &str) -> ([u8; KEY_WINDOW], u8, Option<Box<[u8]>>) {
    let mut window = [0u8; KEY_WINDOW];
    let len = key.len() + 4;
    if len > KEY_WINDOW {
        let mut quoted = Vec::with_capacity(len);
        quoted.extend_from_slice(b",\"");
        quoted.extend_from_slice(key.as_bytes());
        quoted.extend_from_slice(b"\":");
        return (window, 0, Some(quoted.into()));
    }
    window[..2].copy_from_slice(b",\"");
    window[2..len - 2].copy_from_slice(key.as_bytes());
    window[len - 2..len].copy_from_slice(b"\":");
    (window, len as u8, None)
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
}
