// The planner: one walk over the query as written.
//
// A fetch's selection is a small tree of PNodes. Most nodes just point at a
// written field / inline fragment; the planner only adds keys, __typename and
// `... on T` wrappers. Fragments are planned once per (fragment, subgraph): the
// local part becomes a fragment "variant" printed as a named fragment, and the
// parts that need another subgraph ("escapes") get replayed at each spread.

use std::rc::Rc;

use super::cond;
use super::lex::{FxHasher, FxMap, Interner};
use super::op::{Op, Sel, Span};
use super::schema::{bit, set_bit, KeySel, Schema, SubgraphId, TypeId, F_REQUIRES, NONE};

mod context;
mod defer;
mod escape;
mod fetches;
mod requires;
mod root;
mod select;
mod walk;
pub(crate) use self::defer::written_alike;

use self::context::{ContextReads, ContextSet};
use self::defer::DeferWalk;
use self::escape::{Chains, DeepPass, UnitKey};
use self::fetches::{BlockKey, FetchMemos, Nth};
use self::requires::ReqSite;
use self::root::{DeferredRoot, MutationKey, RootSeq};
use self::select::Found;
use self::walk::{PieceKey, ReplayDone, ReplayKey, VariantKey};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SelectionKind {
    Root,
    Field(u32),
    Inline(u32),
    On(TypeId),
    Spread(u32, u32),    // (variant, written spread)
    Added(u32),          // planner-added field, schema name id
    Cond(Span),          // `... @include(..)` wrapper carried into another subgraph
    Shared(u32, TypeId), // sub-selection planned once, shared by several object types
    Unit(u32, TypeId),   // an escaped field planned once (root, entity type)
    Req(u32),            // planner-added field with arguments (index into `reqf`), aliased
    Typed(u32, TypeId), // written field aliased `key__Type` (the subgraph types it differently), renamed back
    Not(Span),          // `... @skip(..)` for a written `@include(..)` and back: one directive
    NoneOf(u32),        // `... @include(if: $__none_k)`: on unless every atom of `nones[k]` holds
}

/// What a selection is planned under: `kind`, in the size of a `Span`
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Guard(Span);

#[derive(Clone, Copy)]
enum GuardKind {
    /// a list of directives, as written
    Dirs(Span),
    /// on unless every atom of `Plan::nones`' entry holds
    NoneOf(u32),
}

impl Guard {
    fn dirs(dirs: Span) -> Self {
        debug_assert!(dirs.0 != NONE, "it reads as `none_of`");
        Guard(dirs)
    }

    fn none_of(k: u32) -> Self {
        Guard((NONE, k))
    }

    fn kind(self) -> GuardKind {
        match self.0 {
            (NONE, k) => GuardKind::NoneOf(k),
            dirs => GuardKind::Dirs(dirs),
        }
    }

    /// The node for what's under it
    fn wrapper(self) -> SelectionKind {
        match self.kind() {
            GuardKind::Dirs(dirs) => SelectionKind::Cond(dirs),
            GuardKind::NoneOf(k) => SelectionKind::NoneOf(k),
        }
    }
}

/// What selection nodes already hold. One map, as it's sized up front for every plan: the top bits
/// of a key's second half say which kind it is
struct AtNode(FxMap<(u32, u32), u32>);

impl AtNode {
    const INLINE: u32 = 1 << 31;
    const UNIT: u32 = 1 << 30;
    const PIECE: u32 = 1 << 29;

    fn key(node: u32, id: u32, kind: u32) -> (u32, u32) {
        debug_assert!(id < Self::PIECE, "{id} runs into the kind's bits");
        (node, id | kind)
    }

    /// The node below `node` for written fields with this `field_signature`
    fn field(&self, node: u32, signature: u32) -> Option<u32> {
        self.0.get(&Self::key(node, signature, 0)).copied()
    }

    fn set_field(&mut self, node: u32, signature: u32, field: u32) {
        self.0.insert(Self::key(node, signature, 0), field);
    }

    /// `set_field`, unless there's one
    fn add_field(&mut self, node: u32, signature: u32, field: u32) {
        let key = Self::key(node, signature, 0);
        self.0.entry(key).or_insert(field);
    }

    /// The node below `node` for written inline fragment `iid`
    fn inline(&self, node: u32, iid: u32) -> Option<u32> {
        self.0.get(&Self::key(node, iid, Self::INLINE)).copied()
    }

    fn set_inline(&mut self, node: u32, iid: u32, inline: u32) {
        self.0.insert(Self::key(node, iid, Self::INLINE), inline);
    }

    /// Notes the piece with this root at `node`: false when it was there, escapes and all
    fn add_piece(&mut self, node: u32, root: u32) -> bool {
        let key = Self::key(node, root, Self::PIECE);
        self.0.insert(key, root).is_none()
    }

    /// `add_piece` for a unit, planned there for `path`: what's noted of it when it was there, and
    /// None when not. That's the path, with `Replays::SPAN` set a span (see `replay_unit`), or
    /// NONE once the fetches below it aren't kept to one path
    fn add_unit(&mut self, node: u32, root: u32, path: u32) -> Option<&mut u32> {
        use std::collections::hash_map::Entry;
        match self.0.entry(Self::key(node, root, Self::UNIT)) {
            Entry::Occupied(at) => Some(at.into_mut()),
            Entry::Vacant(at) => {
                at.insert(path);
                None
            }
        }
    }

    fn unit(&mut self, node: u32, root: u32) -> Option<&mut u32> {
        self.0.get_mut(&Self::key(node, root, Self::UNIT))
    }

    fn has_unit(&self, node: u32, root: u32) -> bool {
        self.0.contains_key(&Self::key(node, root, Self::UNIT))
    }
}

/// What's planned once and referenced from everywhere it's needed
#[derive(Default)]
struct Planned {
    /// selection sets: (root node, escapes)
    pieces: FxMap<PieceKey, (u32, (u32, u32))>,
    /// what escapes fetch: (root node, escapes)
    units: FxMap<UnitKey, (u32, (u32, u32))>,
    /// fragments, by index in `Plan::variants`
    variants: FxMap<VariantKey, u32>,
}

/// Where each written field and selection set sits, for `key_shared`
pub(crate) struct SetLinks {
    /// field -> the set it's written in
    field_in: Vec<u32>,
    /// set -> the set an inline fragment with it is written in (NONE when not an inline's)
    inline_in: Vec<u32>,
    /// set -> the fragment it's the selection of (NONE when not a fragment's)
    frag_of: Vec<u32>,
    /// set -> the field it's the sub-selection of (NONE when not a field's), for `same_place` only
    field_of: Vec<u32>,
    /// set -> a field's sub-selection (or the root)
    field_level: Vec<bool>,
    /// (fragment, set a spread of it is written in), sorted
    spread_in: Vec<(u32, u32)>,
    /// see `same_place`
    same_place: FxMap<u32, Rc<[u32]>>,
}

impl SetLinks {
    fn new(op: &Op) -> Self {
        let n = op.sets.len();
        let mut l = SetLinks {
            field_in: vec![NONE; op.fields.len()],
            inline_in: vec![NONE; n],
            frag_of: vec![NONE; n],
            field_of: Vec::new(),
            field_level: vec![false; n],
            spread_in: Vec::new(),
            same_place: FxMap::default(),
        };
        for set in 0..n as u32 {
            for sel in op.set(set) {
                match *sel {
                    Sel::Field(f) => l.field_in[f as usize] = set,
                    Sel::Inline(i) => l.inline_in[op.inlines[i as usize].set as usize] = set,
                    Sel::Spread(sp) => l.spread_in.push((op.spreads[sp as usize].frag, set)),
                }
            }
        }
        l.spread_in.sort_unstable();
        for (i, f) in op.frags.iter().enumerate() {
            if f.set != NONE {
                l.frag_of[f.set as usize] = i as u32;
            }
        }
        for f in &op.fields {
            if f.set != NONE {
                l.field_level[f.set as usize] = true;
            }
        }
        if op.root != NONE {
            l.field_level[op.root as usize] = true;
        }
        l
    }

    /// The field-level sets `set` ends up in, through inline fragments and spreads
    fn up(&self, set: u32, frags: &mut Vec<u32>, out: &mut Vec<u32>) {
        if set == NONE {
            return;
        }
        if self.field_level[set as usize] {
            out.push(set);
        }
        let inline_in = self.inline_in[set as usize];
        if inline_in != NONE {
            return self.up(inline_in, frags, out);
        }
        let frag = self.frag_of[set as usize];
        // a cycle is invalid anyway, just don't loop on one
        if frag == NONE || frags.contains(&frag) {
            return;
        }
        frags.push(frag);
        let at = self.spread_in.partition_point(|&(f, _)| f < frag);
        for &(f, s) in &self.spread_in[at..] {
            if f != frag {
                break;
            }
            self.up(s, frags, out);
        }
        frags.pop();
    }

    /// The written fields that share a response key and a place with field `fid`, itself too: next
    /// to it, or in another copy of a field it's in (`pet { a } pet { a }`). Worked out once per
    /// field: a field in a fragment is in every place the fragment is spread
    fn same_place(&mut self, op: &Op, fid: u32) -> Rc<[u32]> {
        if let Some(known) = self.same_place.get(&fid) {
            return known.clone();
        }
        if self.field_of.is_empty() {
            self.field_of = vec![NONE; op.sets.len()];
            for (i, f) in op.fields.iter().enumerate().filter(|(_, f)| f.set != NONE) {
                self.field_of[f.set as usize] = i as u32;
            }
        }
        let mut parents = Vec::new();
        let (mut frags, mut todo) = (FxSet::default(), vec![self.field_in[fid as usize]]);
        while let Some(set) = todo.pop() {
            let (field, frag) = (self.field_of[set as usize], self.frag_of[set as usize]);
            if self.inline_in[set as usize] != NONE {
                todo.push(self.inline_in[set as usize]);
            } else if frag == NONE {
                parents.push((set, field));
            } else if frags.insert(frag) {
                let at = self.spread_in.partition_point(|&(f, _)| f < frag);
                let spreads = self.spread_in[at..].iter().take_while(|x| x.0 == frag);
                todo.extend(spreads.map(|x| x.1));
            }
        }
        let mut sets = Vec::new();
        for (set, field) in parents {
            if sets.contains(&set) {
                continue;
            }
            sets.push(set);
            if field != NONE {
                let copies = self.same_place(op, field);
                sets.extend(copies.iter().map(|&f| op.fields[f as usize].set));
            }
        }
        sets.sort_unstable();
        sets.dedup();
        let (mut found, mut frags) = (Vec::new(), FxSet::default());
        while let Some(set) = sets.pop() {
            for sel in op.set(set) {
                match *sel {
                    Sel::Field(f) if op.fields[f as usize].key == op.fields[fid as usize].key => {
                        found.push(f)
                    }
                    Sel::Field(_) => {}
                    Sel::Inline(i) => sets.push(op.inlines[i as usize].set),
                    Sel::Spread(sp) => {
                        let frag = op.spreads[sp as usize].frag;
                        if frags.insert(frag) {
                            sets.push(op.frags[frag as usize].set);
                        }
                    }
                }
            }
        }
        let found: Rc<[u32]> = found.into();
        self.same_place.insert(fid, found.clone());
        found
    }
}

/// The type each selection set is on, NONE when not known
fn set_types(s: &Schema, op: &Op, root: TypeId) -> Vec<TypeId> {
    let mut types = vec![NONE; op.sets.len()];
    let mut todo = vec![(op.root, root)];
    let on = |cond| s.type_by_name(op.text(cond)).unwrap_or(NONE);
    todo.extend(op.frags.iter().map(|f| (f.set, on(f.cond))));
    while let Some((set, ty)) = todo.pop() {
        if set == NONE || ty == NONE {
            continue;
        }
        types[set as usize] = ty;
        for sel in op.set(set) {
            match *sel {
                Sel::Field(f) => {
                    let f = &op.fields[f as usize];
                    let ret = s.field(ty, f.name).map(|x| s.fields[x as usize].ret);
                    todo.push((f.set, ret.unwrap_or(NONE)));
                }
                Sel::Inline(i) => {
                    let i = &op.inlines[i as usize];
                    todo.push((i.set, i.cond.map_or(ty, on)));
                }
                Sel::Spread(_) => {}
            }
        }
    }
    types
}

/// How many written fields of `set` (inline fragments and spreads flattened) have `key`
fn key_count(op: &Op, set: u32, key: u32, frags: &mut Vec<u32>) -> usize {
    let mut n = 0;
    for sel in op.set(set) {
        n += match *sel {
            Sel::Field(f) => (op.fields[f as usize].key == key) as usize,
            Sel::Inline(i) => key_count(op, op.inlines[i as usize].set, key, frags),
            Sel::Spread(sp) => {
                let frag = op.spreads[sp as usize].frag;
                if frags.contains(&frag) {
                    continue;
                }
                frags.push(frag);
                let n = key_count(op, op.frags[frag as usize].set, key, frags);
                frags.pop();
                n
            }
        };
    }
    n
}

/// `key__Type`: the response key of a field a subgraph types its own way, planned under a
/// concrete type. If the operation writes that key itself, or the schema has a field of that
/// name the planner may select right beside it, `_2`, `_3`… goes on until it's free
pub fn typed_alias(keys: &Interner, s: &Schema, key: &str, ty: &str) -> String {
    let mut out = String::new();
    push_typed_alias(&mut out, keys, s, key, ty);
    out
}

/// `typed_alias` written onto `out`
pub fn push_typed_alias(out: &mut String, keys: &Interner, s: &Schema, key: &str, ty: &str) {
    use std::fmt::Write;
    let start = out.len();
    out.push_str(key);
    out.push_str("__");
    out.push_str(ty);
    let base = out.len();
    let mut n = 2u32;
    let taken = |a: &str| keys.get(a).is_some() || s.names_like_ours && s.names.get(a).is_some();
    while taken(&out[start..]) {
        out.truncate(base);
        let _ = write!(out, "_{n}");
        n += 1;
    }
}

/// `req_alias` written onto `out` with hash seed `seed`. `tag`: which type a field typed
/// differently by sibling types is aliased for (see `check_apart`), 0 for none
fn push_seeded_alias(out: &mut String, name: &str, args: &str, tag: u32, seed: u32) {
    use std::fmt::Write;
    let mut h: u32 = 0x811c9dc5 ^ seed;
    for b in arg_bytes(args) {
        h = (h ^ b as u32).wrapping_mul(0x01000193);
    }
    let _ = write!(out, "{name}_{h:08x}");
    if tag != 0 {
        let _ = write!(out, "_{tag}");
    }
}

/// Might `key` be one of our generated aliases (`_` and 8 hex digits in it, or `__` past
/// the start like `title__Book`)?
pub(crate) fn looks_generated(key: &str) -> bool {
    key.get(1..).is_some_and(|k| k.contains("__"))
        || key
            .as_bytes()
            .windows(9)
            .any(|w| w[0] == b'_' && w[1..].iter().all(u8::is_ascii_hexdigit))
}

/// Arguments as written, minus what doesn't change their meaning (see `ArgBytes`).
pub fn bare_args(args: &str) -> String {
    // only ASCII bytes get dropped or added, so it's still UTF-8
    String::from_utf8(arg_bytes(args).collect()).unwrap_or_default()
}

/// Same arguments as written, in the same order, however they're spaced.
pub fn same_arg_text(a: &str, b: &str) -> bool {
    a == b || arg_bytes(a).eq(arg_bytes(b))
}

/// Same arguments in any order: `(a: 1, b: 2)` and `(b:2 a:1)` are the same, and so are
/// the fields of input objects at any depth.
pub fn same_arg_set(a: &str, b: &str) -> bool {
    if same_arg_text(a, b) {
        return true;
    }
    match (sorted_args(a), sorted_args(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// `bare_args` with the arguments and every object's fields sorted by name, `None` if it
/// can't read them
fn sorted_args(args: &str) -> Option<Vec<u8>> {
    let v: Vec<u8> = arg_bytes(args).collect();
    let (mut i, mut out) = (0, Vec::with_capacity(v.len()));
    sorted_value(&v, &mut i, &mut out)?;
    Some(out)
}

/// One value of `bare_args` bytes from `v[*i]` onto `out`, `(…)` and `{…}` sorted
fn sorted_value(v: &[u8], i: &mut usize, out: &mut Vec<u8>) -> Option<()> {
    skip_space(v, i);
    let open = *v.get(*i)?;
    *i += 1;
    match open {
        b'(' | b'{' => {
            let close = if open == b'(' { b')' } else { b'}' };
            let mut items: Vec<Vec<u8>> = Vec::new();
            loop {
                skip_space(v, i);
                if *v.get(*i)? == close {
                    *i += 1;
                    break;
                }
                let mut item = Vec::new();
                while v.get(*i).is_some_and(|&b| is_word(b)) {
                    item.push(v[*i]);
                    *i += 1;
                }
                skip_space(v, i);
                if item.is_empty() || *v.get(*i)? != b':' {
                    return None;
                }
                *i += 1;
                item.push(b':');
                sorted_value(v, i, &mut item)?;
                items.push(item);
            }
            items.sort_unstable();
            out.push(open);
            for (n, item) in items.iter().enumerate() {
                if n > 0 {
                    out.push(b' ');
                }
                out.extend_from_slice(item);
            }
            out.push(close);
        }
        b'[' => {
            out.push(open);
            let mut first = true;
            loop {
                skip_space(v, i);
                if *v.get(*i)? == b']' {
                    *i += 1;
                    break;
                }
                if !first {
                    out.push(b' ');
                }
                first = false;
                sorted_value(v, i, out)?;
            }
            out.push(b']');
        }
        b'"' => {
            // copied as written, up to the closing quote
            let len = string_len(&v[*i..], false)?;
            out.extend_from_slice(&v[*i - 1..*i + len + 1]);
            *i += len + 1;
        }
        _ => {
            // a variable, number, enum value or `true`/`false`/`null`
            if !(open == b'$' || is_word(open)) {
                return None;
            }
            let start = out.len();
            out.push(open);
            while v.get(*i).is_some_and(|&b| is_word(b)) {
                out.push(v[*i]);
                *i += 1;
            }
            normalize_float(out, start);
        }
    }
    Some(())
}

/// A float token at `out[start..]` written by its value, so `1.0`, `1.00` and `10e-1` read
/// the same. Ints and everything else stay as written: `1` and `1.0` aren't the same value
fn normalize_float(out: &mut Vec<u8>, start: usize) {
    let token = &out[start..];
    if !(token[0].is_ascii_digit() || token[0] == b'-') {
        return;
    }
    if !token.iter().any(|b| matches!(b, b'.' | b'e' | b'E')) {
        return;
    }
    let Some(n) = std::str::from_utf8(token)
        .ok()
        .and_then(|t| t.parse::<f64>().ok())
        .filter(|n| n.is_finite())
    else {
        return;
    };
    out.truncate(start);
    // `+ 0.0` turns `-0.0` into `0.0`, they're equal floats
    out.extend_from_slice(format!("{:?}", n + 0.0).as_bytes());
}

fn skip_space(v: &[u8], i: &mut usize) {
    while v.get(*i) == Some(&b' ') {
        *i += 1;
    }
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'.') || b >= 0x80
}

/// The bytes of written arguments without whitespace, commas and comments outside strings,
/// but with one space where two names, numbers or strings would run together. Strings are
/// written by what they stand for: escapes decoded, block strings as plain ones. So
/// `(a: [1, 2])` and `(a:[1 2])` are the same, and so are `"A"`, `"\u0041"` and `"""A"""`,
/// while `[1,2]` and `[12]`, `"U SD"` and `"USD"`, or `["",""]` and `[""""]`, aren't.
pub fn arg_bytes(args: &str) -> ArgBytes<'_> {
    ArgBytes {
        s: args,
        i: 0,
        raw: 0,
        pend: Vec::new(),
        pi: 0,
        gap: false,
        word: false,
    }
}

pub struct ArgBytes<'a> {
    s: &'a str,
    i: usize,
    /// bytes to pass on as they are (the rest of a string with no escapes)
    raw: usize,
    /// a string that had escapes or was a block string, written again (see `push_string`)
    pend: Vec<u8>,
    pi: usize,
    /// skipped something right after a word or string
    gap: bool,
    /// the last token out was a word or a string
    word: bool,
}

impl Iterator for ArgBytes<'_> {
    type Item = u8;

    fn next(&mut self) -> Option<u8> {
        if let Some(&c) = self.pend.get(self.pi) {
            self.pi += 1;
            return Some(c);
        }
        let b = self.s.as_bytes();
        if self.raw > 0 {
            self.raw -= 1;
            self.i += 1;
            return Some(b[self.i - 1]);
        }
        loop {
            let c = *b.get(self.i)?;
            if c.is_ascii_whitespace() || c == b',' {
                self.i += 1;
            } else if c == b'#' {
                while b.get(self.i).is_some_and(|&c| c != b'\n' && c != b'\r') {
                    self.i += 1;
                }
            } else if b[self.i..].starts_with("\u{feff}".as_bytes()) {
                self.i += 3;
            } else {
                break;
            }
            self.gap |= self.word;
        }
        let c = b[self.i];
        if std::mem::take(&mut self.gap) && (is_word(c) || c == b'"') {
            self.word = false;
            return Some(b' ');
        }
        if c == b'"' {
            self.string();
            return Some(b'"');
        }
        self.i += 1;
        self.word = is_word(c);
        Some(c)
    }
}

impl ArgBytes<'_> {
    /// At a string's opening quote: passes it on as written when it has no escapes, else
    /// queues what it stands for
    fn string(&mut self) {
        let (s, start) = (self.s, self.i);
        self.word = true;
        let block = s[start..].starts_with("\"\"\"");
        let q = if block { 3 } else { 1 };
        let Some(len) = string_len(&s.as_bytes()[start + q..], block) else {
            // not closed: the rest as it is
            self.i = start + 1;
            self.raw = s.len() - self.i;
            return;
        };
        let inner = &s[start + q..start + q + len];
        if !block && !inner.contains('\\') {
            self.i = start + 1;
            self.raw = len + 1;
            return;
        }
        let value = if block {
            Some(graphql_tools::block_value(inner))
        } else {
            super::schema::unescape(inner)
        };
        let Some(value) = value else {
            // a bad escape: compared as written
            self.i = start + 1;
            self.raw = len + q;
            return;
        };
        self.pend.clear();
        self.pi = 0;
        for &x in value.as_bytes() {
            if x == b'"' || x == b'\\' {
                self.pend.push(b'\\');
            }
            self.pend.push(x);
        }
        self.pend.push(b'"');
        self.i = start + q + len + q;
    }
}

/// A string token (quotes included) written the one way: what it stands for, quoted, with
/// only `"` and `\\` escaped. None when it's already that way (no escapes, not a block
/// string) or doesn't decode.
pub(crate) fn canonical_string(token: &str) -> Option<String> {
    let block = token.starts_with("\"\"\"");
    if !block && !token.contains('\\') {
        return None;
    }
    let q = if block { 3 } else { 1 };
    let len = string_len(&token.as_bytes()[q..], block)?;
    let inner = &token[q..q + len];
    let value = if block {
        graphql_tools::block_value(inner)
    } else {
        super::schema::unescape(inner)?
    };
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    Some(out)
}

/// Length of a string's inside, `b` starting right after the opening quote(s), `None` if
/// it's never closed
fn string_len(b: &[u8], block: bool) -> Option<usize> {
    let mut j = 0;
    loop {
        match b.get(j..)? {
            [] => return None,
            [b'\\', b'"', b'"', b'"', ..] if block => j += 4,
            [b'"', b'"', b'"', ..] if block => return Some(j),
            [b'\\', _, ..] if !block => j += 2,
            [b'"', ..] if !block => return Some(j),
            _ => j += 1,
        }
    }
}

#[derive(Clone, Copy)]
pub struct SelectionNode {
    pub kind: SelectionKind,
    pub first_child: u32,
    pub last_child: u32,
    pub next_sibling: u32,
}

pub struct Fetch {
    pub sg: SubgraphId,
    pub root: u32,
    pub parent: u32,
    pub path: u32,
    pub wave: u32,
    /// representation shape per type
    pub reps: Vec<RepresentationPlan>,
    /// fetches other than the parent this one waits for (they provide @requires fields)
    pub extra_dependencies: Vec<u32>,
    /// holds fields with @requires: kept apart from the plain fetch at the same path
    pub has_requires: bool,
    /// a root query merged in at `path` (a field returning the query type
    /// there): has a parent, sends no representations
    pub is_nested_query: bool,
    /// @fromContext arguments of fields resolved here: (field, argument
    /// index, path of the ancestor the value is read from)
    pub ctx: Vec<(u32, u32, u32)>,
    /// deferred block it belongs to (index into `defers`), NONE: primary
    pub defer: u32,
}

/// A fragment as written in the operation: an inline fragment or a fragment spread, by index
/// into `Op::inlines` or `Op::spreads`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum FragRef {
    Inline(u32),
    Spread(u32),
}

impl FragRef {
    /// The bit that marks a spread in a packed id
    const SPREAD: u32 = 1 << 29;

    /// The planner keeps a fragment in one `u32`, in its walk state and in `Defer::inline`: an
    /// inline fragment's index as it is, a spread's with a tag bit set.
    pub fn pack(self) -> u32 {
        match self {
            FragRef::Inline(i) => {
                debug_assert!(i < Self::SPREAD);
                i
            }
            FragRef::Spread(i) => {
                debug_assert!(i < Self::SPREAD);
                i | Self::SPREAD
            }
        }
    }

    /// Reads an id `pack` made
    pub fn unpack(id: u32) -> Self {
        if id & Self::SPREAD != 0 {
            FragRef::Spread(id & !Self::SPREAD)
        } else {
            FragRef::Inline(id)
        }
    }

    /// Its directives
    pub fn dirs(self, op: &Op) -> Span {
        match self {
            FragRef::Inline(i) => op.inlines[i as usize].dirs,
            FragRef::Spread(i) => op.spreads[i as usize].dirs,
        }
    }

    /// Its selection set
    pub fn set(self, op: &Op) -> u32 {
        match self {
            FragRef::Inline(i) => op.inlines[i as usize].set,
            FragRef::Spread(i) => op.frags[op.spreads[i as usize].frag as usize].set,
        }
    }
}

/// A `... @defer` fragment placed at a path.
pub struct Defer {
    /// The fragment, packed (see `FragRef::pack`)
    pub inline: u32,
    pub path: u32,
    /// the block it's nested in (NONE: primary)
    pub parent: u32,
}

#[derive(Clone, PartialEq)]
pub struct RepresentationPlan {
    pub ty: TypeId,
    /// key index in the schema
    pub key: u32,
    /// fields resolved here whose @requires fields ride along in the representation
    pub requiring_fields: Vec<u32>,
    /// the objects it's sent for, when `ty` is abstract and only some of its
    /// objects need it here (empty: all of them)
    pub objs: Vec<TypeId>,
}

impl RepresentationPlan {
    /// The types the representation is written for: `ty`, or each of `objs`.
    pub fn types(&self) -> &[TypeId] {
        if self.objs.is_empty() {
            std::slice::from_ref(&self.ty)
        } else {
            &self.objs
        }
    }
}

impl Fetch {
    pub fn is_entity(&self) -> bool {
        self.parent != NONE && !self.is_nested_query
    }
}

pub struct FragmentVariant {
    pub frag: u32,
    pub sg: SubgraphId,
    pub ty: TypeId,
    /// the spread site's type when it rules out some of `ty`'s objects; the
    /// body is planned under it so branches that can't match there drop out
    pub outer: TypeId,
    pub root: u32,
    pub esc: (u32, u32),
    pub empty: bool,
}

#[derive(Clone, Copy)]
pub struct Escape {
    rel: u32,
    ty: TypeId,
    sg: SubgraphId,
    field: Item,
    conds: u32,
    /// index into its type's keys, `NONE` when it's fetched through its parent field. For a list
    /// it's `list_field`; not used with `query`
    key: u32,
    outer: TypeId,
    range: (u32, u32),
    req: bool,
    /// the key's fields come from other subgraphs first (`hop_key`)
    hop: bool,
    /// a field of the root query type below the root: a root query of its
    /// own owner, merged in at the path (`query_fetch`)
    query: bool,
    /// keys to add at the escape's position (index into `parked_keys`), added only
    /// when the escape is actually planned somewhere
    parked: u32,
    /// object type the escape sits on, to drop it at spreads where that type
    /// can't show up (NONE: an abstract position, never dropped that way)
    at: TypeId,
    root_obj: TypeId,
    /// several owners, none is the subgraph it escapes from: the owner is
    /// picked when it's planned in a fetch (see `pick_owners`)
    multi: bool,
    /// for a reference to a fragment's list: the type condition its spread
    /// adds to the first segment of the paths in it (NONE if none)
    on: TypeId,
    /// the `... @defer` fragment (inline fragment index) it's fetched for, NONE if none
    defer: u32,
}

impl Escape {
    /// `field` on `ty`, fetched from `sg`: no key, conditions or flags yet
    fn new(ty: TypeId, sg: SubgraphId, field: Item) -> Self {
        Escape {
            rel: 0,
            ty,
            sg,
            field,
            conds: NONE,
            key: NONE,
            outer: ty,
            range: (0, 0),
            req: false,
            hop: false,
            query: false,
            parked: NONE,
            at: NONE,
            root_obj: NONE,
            multi: false,
            on: NONE,
            defer: NONE,
        }
    }

    /// A reference to the escapes `range`, planned on `ty` in `sg`. `below`: see `list_field`
    fn list(ty: TypeId, sg: SubgraphId, range: (u32, u32), below: u32) -> Self {
        Escape {
            range,
            key: below,
            ..Escape::new(ty, sg, Item::LIST)
        }
    }

    /// `field` of the query type `ty`, below the root: a root query of its own to `sg`
    fn root_query(ty: TypeId, sg: SubgraphId, field: Item) -> Self {
        Escape {
            key: 0,
            query: true,
            at: ty,
            ..Escape::new(ty, sg, field)
        }
    }

    fn is_list(&self) -> bool {
        self.field == Item::LIST
    }

    /// For a list, the written field it's the selection of, `NONE` for a fragment spread's
    fn list_field(&self) -> u32 {
        debug_assert!(self.is_list());
        self.key
    }

    /// No key to fetch it by: it goes with its parent field (`lift`)
    fn keyless(&self) -> bool {
        debug_assert!(!self.is_list());
        self.key == NONE
    }
}

/// Response paths as a trie of (parent, type condition, response key). The
/// type condition is the one the field was selected under (NONE if none), so
/// `... on A { x }` and `... on B { x }` are different paths: what's fetched
/// below them can't mix, even when both hold the same type.
#[derive(Default)]
pub struct Paths {
    /// (parent, response key, lists deep, type condition)
    pub nodes: Vec<(u32, u32, u8, TypeId)>,
    map: FxMap<(u32, u32, TypeId), u32>,
    /// the same path with every type condition left out
    pub plain: Vec<u32>,
}

impl Paths {
    fn new(n: usize) -> Self {
        let mut p = Paths {
            nodes: Vec::with_capacity(n),
            map: map_for(n),
            plain: Vec::with_capacity(n),
        };
        p.nodes.push((NONE, NONE, 0, NONE));
        p.plain.push(0);
        p
    }
    pub fn child(&mut self, parent: u32, key: u32, list: u8, on: TypeId) -> u32 {
        if let Some(&id) = self.map.get(&(parent, key, on)) {
            return id;
        }
        let pp = self.plain[parent as usize];
        let plain = if on == NONE && pp == parent {
            NONE
        } else {
            self.child(pp, key, list, NONE)
        };
        let id = self.nodes.len() as u32;
        self.nodes.push((parent, key, list, on));
        self.plain.push(if plain == NONE { id } else { plain });
        self.map.insert((parent, key, on), id);
        id
    }
    pub fn concat(&mut self, base: u32, rel: u32) -> u32 {
        if rel == 0 {
            return base;
        }
        let (p, k, l, on) = self.nodes[rel as usize];
        let b = self.concat(base, p);
        self.child(b, k, l, on)
    }
    /// `concat`, with type condition `on` on the first segment of `rel`
    /// unless it has one of its own.
    pub fn concat_on(&mut self, base: u32, rel: u32, on: TypeId) -> u32 {
        if rel == 0 || on == NONE {
            return self.concat(base, rel);
        }
        let (p, k, l, o) = self.nodes[rel as usize];
        if p == 0 {
            return self.child(base, k, l, if o == NONE { on } else { o });
        }
        let b = self.concat_on(base, p, on);
        self.child(b, k, l, o)
    }
    /// Is every object at `b` one at `a`? They're the same but for their type conditions
    fn covers(&self, s: &Schema, mut a: u32, mut b: u32) -> bool {
        while a != b && a != 0 && b != 0 {
            let ((up_a, .., x), (up_b, .., y)) = (self.nodes[a as usize], self.nodes[b as usize]);
            if !s.covers(x, y) {
                return false;
            }
            (a, b) = (up_a, up_b);
        }
        a == b
    }
    /// `p` with type condition `on` on the segment right below its prefix `at`, unless it has one
    pub fn with_on(&mut self, p: u32, at: u32, on: TypeId) -> u32 {
        if p == 0 {
            return p;
        }
        let (parent, k, l, o) = self.nodes[p as usize];
        if parent == at {
            return if o == NONE {
                self.child(at, k, l, on)
            } else {
                p
            };
        }
        let b = self.with_on(parent, at, on);
        self.child(b, k, l, o)
    }
    /// `p` with its prefix `from` swapped for `to` (NONE when `from` isn't a prefix)
    pub fn rebase(&mut self, p: u32, from: u32, to: u32) -> u32 {
        if p == from {
            return to;
        }
        if p == 0 {
            return NONE;
        }
        let (parent, k, l, on) = self.nodes[p as usize];
        let b = self.rebase(parent, from, to);
        if b == NONE {
            return NONE;
        }
        self.child(b, k, l, on)
    }
    /// Fields from the root to `p`
    pub fn depth(&self, mut p: u32) -> usize {
        let mut n = 0;
        while p != 0 {
            n += 1;
            p = self.nodes[p as usize].0;
        }
        n
    }
    /// (response key, list, type condition) from the root down
    pub fn segments(&self, p: u32) -> Vec<(u32, u8, TypeId)> {
        let mut v = Vec::new();
        self.add_segments(p, &mut v);
        v
    }

    /// `segments`, after what's in `v`
    pub fn add_segments(&self, mut p: u32, v: &mut Vec<(u32, u8, TypeId)>) {
        let start = v.len();
        while p != 0 {
            let (parent, k, l, on) = self.nodes[p as usize];
            v.push((k, l, on));
            p = parent;
        }
        v[start..].reverse();
    }
}

/// What an escape fetches: a written field, inline fragment or fragment spread, a field fetched
/// through its parent, or `LIST`, a reference to another escape list. The kind goes in the top
/// bits, so it stays a `u32` and keys memos as one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Item(u32);

#[derive(Clone, Copy)]
enum ItemKind {
    List,
    Field(u32),
    Inline(u32),
    Spread(u32),
    /// index into `chains`: the parent's position has a key the owner can use, the field's
    /// own doesn't
    Chain(u32),
}

impl Item {
    const LIST: Item = Item(NONE);
    const INLINE: u32 = 1 << 30;
    const SPREAD: u32 = 1 << 29;
    const CHAIN: u32 = 1 << 28;
    const TAGS: u32 = Self::INLINE | Self::SPREAD | Self::CHAIN;

    fn field(f: u32) -> Self {
        Self::tagged(f, 0)
    }
    fn inline(i: u32) -> Self {
        Self::tagged(i, Self::INLINE)
    }
    fn spread(sp: u32) -> Self {
        Self::tagged(sp, Self::SPREAD)
    }
    fn chain(ci: u32) -> Self {
        Self::tagged(ci, Self::CHAIN)
    }
    fn tagged(id: u32, tag: u32) -> Self {
        debug_assert!(id < Self::CHAIN, "{id} runs into the kind's bits");
        Item(id | tag)
    }

    fn kind(self) -> ItemKind {
        match self.0 {
            NONE => ItemKind::List,
            x if x & Self::INLINE != 0 => ItemKind::Inline(x & !Self::INLINE),
            x if x & Self::SPREAD != 0 => ItemKind::Spread(x & !Self::SPREAD),
            x if x & Self::CHAIN != 0 => ItemKind::Chain(x & !Self::CHAIN),
            x => ItemKind::Field(x),
        }
    }

    /// The written field, `None` for every other kind
    fn written(self) -> Option<u32> {
        (self.0 & Self::TAGS == 0).then_some(self.0)
    }

    /// The written field, for an item known to be one
    fn field_id(self) -> u32 {
        debug_assert!(self.written().is_some());
        self.0
    }

    /// The item as one number, different for every item of every kind: for memo keys and
    /// for items that stand for themselves
    fn encoded(self) -> u32 {
        self.0
    }

    fn chain_index(self) -> Option<u32> {
        match self.kind() {
            ItemKind::Chain(ci) => Some(ci),
            _ => None,
        }
    }
}
#[cfg(test)]
#[test]
fn argument_text_compares_by_meaning() {
    let bare = |a: &str| bare_args(a);
    assert_eq!(bare("(a: [1, 2], b: $v)"), "(a:[1 2]b:$v)");
    assert_ne!(bare("(a:[1,2])"), bare("(a:[12])"));
    assert_ne!(bare(r#"(c:"USD")"#), bare(r#"(c:"US D")"#));
    // strings keep commas, escaped quotes and `\"""` in block strings
    assert_eq!(bare(r#"(c: "a, \" b")"#), r#"(c:"a, \" b")"#);
    assert_eq!(
        bare(r#"(c: """x \""" , y""" d: 1)"#),
        r#"(c:"x \"\"\" , y" d:1)"#
    );
    // escapes, block strings, comments and a BOM mean the same as the plain spelling
    assert!(same_arg_text(r#"(t:"A")"#, r#"(t:"\u0041")"#));
    assert!(same_arg_text(r#"(t:"A\\/")"#, r#"(t:"\u0041\\\/")"#));
    assert!(same_arg_text("(t:\"A\")", "(t: # c\n \"A\")"));
    assert!(same_arg_text("(t:\"A\")", "(t:\u{feff}\"A\")"));
    assert!(same_arg_text(r#"(t:"A")"#, r#"(t:"""A""")"#));
    assert!(same_arg_text(
        "(t:\"a\\nb\")",
        "(t:\"\"\"\n   a\n   b\n\"\"\")"
    ));
    assert!(same_arg_set(r#"(a:"\u0041" b:1)"#, r#"(b:1 a:"A")"#));
    // quoted items keep apart
    assert!(!same_arg_text(r#"(t:["", "", ""])"#, r#"(t:[""""""])"#));
    assert!(!same_arg_text(r#"(t:["a", "b"])"#, r#"(t:["ab"])"#));
    assert!(!same_arg_set(
        r#"(t:["", "", ""] u:1)"#,
        r#"(u:1 t:[""""""])"#
    ));
    assert!(same_arg_set("(first: 2, offset: 0)", "(offset:0 first:2)"));
    assert!(same_arg_set(
        r#"(a: "x: y" b: [1])"#,
        r#"(b: [1], a: "x: y")"#
    ));
    assert!(!same_arg_set("(first: 2, offset: 0)", "(offset:2 first:0)"));
    // input objects at any depth
    assert!(same_arg_set(
        "(filter: {a: $n, b: {c: 1, d: [{e: 2, f: 3}]}})",
        "(filter:{b:{d:[{f:3 e:2}] c:1} a:$n})"
    ));
    assert!(!same_arg_set("(f: {a: 1, b: 2})", "(f: {a: 2, b: 1})"));
    assert!(!same_arg_set("(f: [1, 2])", "(f: [2, 1])"));
    assert!(same_arg_set(
        r#"(f: {a: """x"" }""", b: "y\" }"})"#,
        r#"(f: {b: "y\" }", a: """x"" }"""})"#
    ));
}

#[cfg(test)]
mod item_tests {
    use super::{Item, ItemKind};

    #[test]
    fn every_kind_reads_back() {
        assert!(matches!(Item::LIST.kind(), ItemKind::List));
        assert!(matches!(Item::field(7).kind(), ItemKind::Field(7)));
        assert!(matches!(Item::inline(7).kind(), ItemKind::Inline(7)));
        assert!(matches!(Item::spread(7).kind(), ItemKind::Spread(7)));
        assert!(matches!(Item::chain(7).kind(), ItemKind::Chain(7)));
        assert_eq!(Item::field(7).written(), Some(7));
        assert_eq!(Item::LIST.written(), None);
        assert_eq!(Item::inline(7).written(), None);
        assert_eq!(Item::chain(7).chain_index(), Some(7));
        assert_eq!(Item::spread(7).chain_index(), None);
        let all = [
            Item::field(7),
            Item::inline(7),
            Item::spread(7),
            Item::chain(7),
            Item::LIST,
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a.encoded(), b.encoded());
            }
        }
    }
}

/// Response key ids past the operation's own (see `key_id`).
const EXTRA_KEY: u32 = 1 << 30;
/// subgraph of a lifted escape nobody can fetch
const NOBODY: SubgraphId = SubgraphId::MAX;

enum Apply {
    Skip,
    Plain(TypeId),
    Direct(TypeId),
    Split(Vec<TypeId>),
}

/// Same field name with other arguments, at any depth. A representation flattens
/// `... on T { }` parts, so their fields count as if they were right here
fn sels_clash(a: &KeySel, b: &KeySel) -> bool {
    let fields = a.fields.iter().enumerate().any(|(i, (n, sa))| {
        b.fields.iter().enumerate().any(|(j, (m, sb))| {
            n == m && (!same_arg_text(&a.fargs[i], &b.fargs[j]) || sels_clash(sa, sb))
        })
    });
    fields
        || a.on.iter().any(|(_, x)| sels_clash(x, b))
        || b.on.iter().any(|(_, y)| sels_clash(a, y))
}

/// Every field of `want` (nested, `... on T` parts too) is in `have`.
fn covers(have: &KeySel, want: &KeySel) -> bool {
    let fields = want
        .fields
        .iter()
        .all(|(n, w)| have.fields.iter().any(|(m, h)| m == n && covers(h, w)));
    fields
        && want
            .on
            .iter()
            .all(|(t, w)| have.on.iter().any(|(u, h)| u == t && covers(h, w)))
}

fn has_type(possible: &[(TypeId, SubgraphId)], o: TypeId) -> bool {
    possible
        .get(possible.partition_point(|e| e.0 < o))
        .is_some_and(|e| e.0 == o)
}

/// What `split_branches` splits a fetch by
#[derive(Default)]
struct Branches {
    /// plain escapes into entity fetches: what a split fetch is rebuilt from
    units: Vec<UnitAt>,
    /// bit per entity fetch: more than units in it, never split
    unsplit: Vec<u64>,
    /// (fetch, parent fetch, unit) for each fetch placed from a unit's escapes: a split moves
    /// the fetch under the branch holding the unit
    from_unit: Vec<(u32, u32, u32)>,
    /// only with `@defer`: for which objects each fetch was placed
    inputs: Vec<InputsAt>,
}

/// `fetch` was placed from `parent`, below `ty` at `path` and under `conds`: what it needs from
/// others (`@requires`) was asked for there
struct InputsAt {
    fetch: u32,
    parent: u32,
    ty: TypeId,
    path: u32,
    conds: u32,
}

impl Branches {
    /// Fetch `f` is now `ids[f]`, `NONE` when it's gone
    fn renumber(&mut self, ids: &[u32]) {
        self.units.retain_mut(|x| {
            x.fetch = ids[x.fetch as usize];
            x.fetch != NONE
        });
        self.from_unit.retain_mut(|(f, parent, _)| {
            (*f, *parent) = (ids[*f as usize], ids[*parent as usize]);
            *f != NONE && *parent != NONE
        });
        self.inputs.retain_mut(|x| {
            (x.fetch, x.parent) = (ids[x.fetch as usize], ids[x.parent as usize]);
            x.fetch != NONE && x.parent != NONE
        });
        let unsplit = std::mem::take(&mut self.unsplit);
        for (f, &id) in ids.iter().enumerate() {
            if id != NONE && bit(&unsplit, f as u32) {
                set_bit(&mut self.unsplit, id);
            }
        }
    }
}

/// A unit placed into an entity fetch by a plain escape (`split_branches`)
#[derive(Clone, Copy)]
struct UnitAt {
    fetch: u32,
    /// typed path, relative to the fetch
    path: u32,
    /// the response key it's selected under, or for anything but a written field the item as a
    /// number (`Item::encoded`)
    key: u32,
    unit: u32,
    ty: TypeId,
    conds: u32,
}

/// Keys (and @requires fields) to select under `node` once its selection is walked.
#[derive(Clone, Copy)]
struct PendingKeySelection {
    node: u32,
    node_ty: TypeId,
    o: TypeId,
    /// type the key belongs to: `o`, or an interface `o` is fetched as
    key_type: TypeId,
    key: u32,
    /// field with @requires in `target` (NONE if none)
    req: u32,
    target: SubgraphId,
    from: SubgraphId,
    /// what a parent field's @provides gives at `node` (see `Ctx::prov`)
    prov: u32,
    /// the key's fields come from other subgraphs first (with `req` a field
    /// of the target: required fields too)
    hop: bool,
    /// the field's own directives: its `@include`/`@skip` go over required fields
    dirs: Span,
}

/// Why part of an operation can't be planned
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IssueKind {
    UnresolvableInterfaceObject,
    UnmergeableFields,
    NoContextAncestor,
    AddedKeyClashesWithAlias,
    RootFragment,
    UnknownField,
    NoOwner,
    RequiresCycle,
    UnknownType,
    NoUsableKey,
    UnprovidableRequires,
    RequiresLoop,
    /// Planning ran past its deadline and stopped
    TimedOut,
}

impl IssueKind {
    pub fn as_str(self) -> &'static str {
        match self {
            IssueKind::UnresolvableInterfaceObject => {
                "interface object no subgraph can resolve the object type of"
            }
            IssueKind::UnmergeableFields => "fields that can't merge in one entity selection",
            IssueKind::NoContextAncestor => "@fromContext with no ancestor that sets the context",
            IssueKind::AddedKeyClashesWithAlias => "planner-added key clashes with a written alias",
            IssueKind::RootFragment => "fragment at the root",
            IssueKind::UnknownField => "unknown field",
            IssueKind::NoOwner => "no owner",
            IssueKind::RequiresCycle => "@requires cycle",
            IssueKind::UnknownType => "unknown type",
            IssueKind::NoUsableKey => "no usable key",
            IssueKind::UnprovidableRequires => "@requires field nobody can provide",
            IssueKind::RequiresLoop => "@requires that loops back on itself",
            IssueKind::TimedOut => "query planning timed out",
        }
    }
}

pub struct PlanningIssue {
    pub kind: IssueKind,
    pub ty: TypeId,
    pub field: u32,
}

#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub visited: usize,
    pub frag_computed: usize,
    pub frag_reused: usize,
    pub splits: usize,
    pub object_variants: usize,
    pub replays: usize,
    pub recorded: usize,
    pub pieces: usize,
    pub pieces_reused: usize,
    /// fields `Planner::clashes` compared
    pub compared: usize,
    /// selections `Planner::list_below` looked through
    pub searched: usize,
    /// escapes replayed and lists of them looked through: far more than fields when a list is
    /// at many paths
    pub steps: usize,
    /// planned twice: some entity paths needed their type conditions
    pub second_pass: bool,
}

/// A `... @defer` escape put off (`replay_at` arguments, the filters it was under)
struct Held {
    c: SelectionContext,
    i: u32,
    base: u32,
    conds: u32,
    filters: Vec<(TypeId, TypeId)>,
    on: TypeId,
    /// `defer_walk.cur` then
    block: u32,
}

#[derive(Clone, Copy)]
struct SelectionContext {
    sg: SubgraphId,
    fetch: u32, // NONE while recording a fragment variant
    node: u32,
    ty: TypeId,
    path: u32,
    conds: u32,
    /// type of the field this selection set belongs to; an inline fragment on
    /// another abstract type narrows `ty` but objects must still fit `outer`
    outer: TypeId,
    /// object type picked by a type condition right at the fragment's root,
    /// so deeper escapes can be dropped at spreads where it can't show up
    root_obj: TypeId,
    /// what a parent field's @provides says this subgraph can resolve here
    /// (index into `provs`), NONE when nothing is provided
    prov: u32,
    /// written type condition this selection is under, relative to its
    /// field (NONE if none); goes into the paths of fields selected here
    on: TypeId,
    /// with `@defer`: the interface of the `... on` that object `ty`'s fields are written under,
    /// NONE when they're right on `ty`
    under: TypeId,
    /// right inside a `... @defer` fragment (its index): every field goes
    /// to an entity fetch of its own, in a deferred block
    defer: u32,
    /// Guards to apply if a deferred field stays in this fetch.
    local_guards: u32,
    /// which other subgraphs could fetch the object here too, and below a union field the
    /// members they all have (index into `scopes`, NONE for none), see `child_scope`
    scope: u32,
}

impl SelectionContext {
    /// Selecting on `ty` at `path` into `node` of `fetch`, with no conditions, type
    /// condition, @provides or @defer around it
    fn new(sg: SubgraphId, fetch: u32, node: u32, ty: TypeId, path: u32) -> Self {
        SelectionContext {
            sg,
            fetch,
            node,
            ty,
            path,
            conds: NONE,
            outer: ty,
            root_obj: NONE,
            prov: NONE,
            on: NONE,
            under: NONE,
            defer: NONE,
            local_guards: NONE,
            scope: NONE,
        }
    }
}

/// Two fields that can't merge (same response key, different field or arguments) met in one
/// entity selection: the paths where that happened, and what entity fetches are keyed by there
#[derive(Default)]
struct Clashes {
    /// plain paths whose entity fetches keep their type conditions (second
    /// pass), and all their prefixes
    typed: FxSet<u32>,
    /// plain paths where two fields that can't merge met in one entity
    /// selection, and all their prefixes
    clashed: FxSet<u32>,
    /// plain paths that clashed (no prefixes): entity
    /// fetches there are keyed by their full typed path
    typed_exact: FxSet<u32>,
    clashed_exact: FxSet<u32>,
    /// path -> the path entity fetches and replays are keyed by (see `fpath`)
    canon: Vec<u32>,
    /// path -> entity fetch key path, once `typed_exact` is set
    fetch_canon: Vec<u32>,
    memo: FxMap<(u32, u32), bool>,
}

impl Clashes {
    fn needs_second_pass(&self) -> bool {
        !self.clashed.is_empty()
    }

    /// The first pass's clashes become the paths the second keeps type conditions in
    fn begin_second_pass(&mut self) {
        self.typed = std::mem::take(&mut self.clashed);
        self.typed_exact = std::mem::take(&mut self.clashed_exact);
    }

    /// Two fields that can't merge met at plain path `plain`: it and every prefix clashed
    fn record(&mut self, plain: u32, paths: &Paths) {
        self.clashed_exact.insert(plain);
        let mut p = plain;
        while p != 0 && self.clashed.insert(p) {
            p = paths.nodes[p as usize].0;
        }
    }
}

/// Fragment replay's bookkeeping
struct Replays {
    /// nested escape lists already replayed (see `ReplayKey`)
    done: FxMap<ReplayKey, ReplayDone>,
    /// entity fetches reached at a typed path, in order (see `replayed`). With `SPAN` set, one of
    /// `spans`: what was reached there was planned before. With `NOTED`, a fetch that was made for
    /// something else and has these objects too (`widen_noted`)
    narrowed: Vec<u32>,
    /// ranges of `narrowed`
    spans: Vec<Reached>,
    /// counts what another branch can't just widen: a list that reached some is planned again
    plan_again: u32,
    /// counts the spans reached again that left fields for `pick_owners`
    left: u32,
    /// bumped when fetches are dropped (see `ReplayDone::gen`)
    gen: u32,
    /// `multi_q` entries `pick_owners` took so far
    multi_off: u32,
    /// first pass: nested replays skipped as already done, so `again` can redo the part under
    /// clashed paths without walking everything again
    skipped: Vec<(SelectionContext, Escape, u32, u32)>,
    /// replay filters, as a stack (see `replay`)
    filters: Vec<(TypeId, TypeId)>,
    /// first pass: every escape placed into an entity fetch (see `skipped`). The last few, the
    /// ones before are in `placed_before`
    placed: Vec<(u32, SelectionContext, Escape)>,
    /// a long list in parts: one that doubles takes up to twice the memory it needs
    placed_before: Vec<Vec<(u32, SelectionContext, Escape)>>,
    /// @fromContext values linked so far (`ctx_link_at`): a list that linked some is planned
    /// again for each branch, see `replayed_end`
    ctx_links: u32,
}

/// A range of `Replays::narrowed`
struct Reached {
    /// the branch it was planned for
    path: u32,
    start: u32,
    end: u32,
    /// the `multi_q` entries it added, as in `ReplayDone`
    multi: (u32, u32),
    /// it left some fields for `pick_owners`, or has a span in it that did
    left: bool,
    /// `Replays::multi_off` when it was planned
    off: u32,
    /// its fetches were widened already
    wide: bool,
    /// widening isn't enough: it linked @fromContext values, or has a span like that in it
    again: bool,
    /// `Replays::gen` when made
    gen: u32,
}

impl Replays {
    const SPAN: u32 = 1 << 31;
    const NOTED: u32 = 1 << 30;

    fn span(&mut self, reached: Reached) -> u32 {
        self.spans.push(reached);
        self.spans.len() as u32 - 1
    }

    /// `d`'s range as a span
    fn list_span(&mut self, d: &walk::ReplayDone) -> u32 {
        let known = d.start != NONE;
        let range = if known { d.start..d.end } else { 0..0 };
        let (mut left, mut again) = (d.multi.0 != d.multi.1, !known || d.multi.0 < self.multi_off);
        for f in range.map(|i| self.narrowed[i as usize]) {
            if f != NONE && f & Self::SPAN != 0 {
                let span = f & !Self::SPAN;
                left |= self.spans[span as usize].left;
                again |= !self.widens(span);
            }
        }
        self.span(Reached {
            path: d.typed,
            start: d.start,
            end: d.end,
            multi: d.multi,
            left,
            off: self.multi_off,
            wide: false,
            again,
            gen: d.gen,
        })
    }

    /// What's in `span` is reached again, for the same branch: the lists being replayed have it
    /// too
    fn note_span(&mut self, span: u32) {
        let s = &self.spans[span as usize];
        if s.wide {
            return;
        }
        if self.widens(span) {
            self.left += s.left as u32;
            self.narrowed.push(Self::SPAN | span);
        } else {
            self.plan_again += 1;
        }
    }

    /// Can another branch go into `span` by `widen_all`? Not when it's too late for the fields it
    /// left for `pick_owners`
    fn widens(&self, span: u32) -> bool {
        let s = &self.spans[span as usize];
        let picked = s.left && s.off != self.multi_off;
        s.wide || !s.again && s.gen == self.gen && !picked
    }

    fn note_placed(&mut self, fetch: u32, c: SelectionContext, e: Escape) {
        const PART: usize = 256;
        if self.placed.len() == PART {
            let full = std::mem::replace(&mut self.placed, Vec::with_capacity(PART));
            self.placed_before.push(full);
        }
        self.placed.push((fetch, c, e));
    }

    /// sized from the operation: `done` grows with every replay
    fn for_op(op: &Op) -> Self {
        Replays {
            done: FxMap::with_capacity_and_hasher(op.fields.len() * 4, Default::default()),
            narrowed: Vec::new(),
            spans: Vec::new(),
            plan_again: 0,
            left: 0,
            gen: 0,
            multi_off: 0,
            skipped: Vec::new(),
            filters: Vec::new(),
            placed: Vec::new(),
            placed_before: Vec::new(),
            ctx_links: 0,
        }
    }
}

/// A planned operation: its selection tree, fetches and what printing them and building the
/// program read. What only planning needs stays in `Planner` and is gone once it's done.
pub struct Plan<'s, 'o> {
    pub s: &'s Schema<'s>,
    pub op: &'o Op<'o>,
    pub nodes: Vec<SelectionNode>,
    pub fetches: Vec<Fetch>,
    /// per fetch, the variable of each `Fetch::ctx` value (`name_contexts`); empty without any
    ctx_names: Vec<Vec<String>>,
    pub variants: Vec<FragmentVariant>,
    pub paths: Paths,
    pub spots: Vec<PlanningIssue>,
    pub stats: Stats,
    /// (guard, the entry of the one around it), `NONE` for none
    pub conds: Vec<(Guard, u32)>,
    /// What `SelectionKind::NoneOf(k)` waits on: on unless all of `nones[k]` hold. The router works
    /// each one out per request and sends it as the `Boolean!` variable `cond::none_name(k)`
    pub nones: Vec<Vec<cond::Atom<'o>>>,
    /// Per `nones` entry: made by `@defer(if:)`, where a null variable reads as true (its
    /// default), not like `@include`/`@skip`'s
    pub defer_nones: Vec<bool>,
    /// (name, arguments as written, tag) of each `SelectionKind::Req`, see `req_alias`
    pub reqf: Vec<(u32, String, u32)>,
    /// (`reqf` entry, first seed) for the few whose alias hash another entry got first, see
    /// `give_alias`. Almost always empty
    alias_seeds: Vec<(u32, u32)>,
    /// (name, tag) of planner-added fields aliased per type in a selection set where sibling
    /// types type them differently (`check_apart`). The executor reads their values there too
    pub apart_tags: Vec<(u32, u32)>,
    pub extra_keys: Vec<String>,
    /// (alias, response key) to rename back in responses (see `SelectionKind::Typed`)
    pub renames: Vec<(String, String)>,
    /// (node, unit) of an escaped field on an abstract entity type: the object types it was
    /// asked for there, empty for all of them. Entities of other types don't need its
    /// conditions to hold (see `cond::any_of_for`).
    pub unit_objs: FxMap<(u32, u32), Vec<TypeId>>,
    pub defers: Vec<Defer>,
    /// (block, fetch): the block reads a list a sibling block's fetch gets, so it waits for that
    /// fetch too (`defer_in_primary`)
    pub defer_reads: Vec<(u32, u32)>,
    /// the last wave a fetch runs in
    pub max_wave: u32,
    /// names the operation uses as a response key for something else:
    /// planner-added fields of that name go under an alias (`added_key`)
    alias_bits: Vec<u64>,
    /// some response key of the operation might look like a generated alias: check them
    /// against its keys (`push_req_alias`)
    keys_like_ours: bool,
    /// the operation has a `... @defer(if: $v)`
    defer_ifs: bool,
}

/// Planning state: the plan being built and everything only building it needs
#[allow(clippy::type_complexity)] // memo keys
struct Planner<'s, 'o> {
    s: &'s Schema<'s>,
    op: &'o Op<'o>,
    plan: Plan<'s, 'o>,
    escapes: Vec<Escape>,
    /// (name, type signature) per tag - 1, see `alias_apart`
    apart_sigs: Vec<(u32, (TypeId, u16, u8))>,
    req_ids: FxMap<(u32, String, u32), u32>,
    /// alias -> `reqf` entry it's given to, see `give_alias`
    given_aliases: FxMap<String, u32>,
    /// `ensure_walk`'s answers after a long walk of a node's children, by (node, name,
    /// sub-selection empty). Children are only ever appended, so an answer holds: what's
    /// before it doesn't change.
    ensured: FxMap<(u32, u32, bool), Found>,
    /// built on first use, see `key_shared`
    set_links: Option<SetLinks>,
    /// `set_types`, once needed
    set_types: Option<Vec<TypeId>>,
    /// `... @defer` escapes put off until the selection they're in is walked whole (`held`)
    held: Vec<Held>,
    /// put `... @defer` escapes off instead of replaying them (see `local`)
    hold: bool,
    /// the field an escape unit is being planned for (see `split_off`)
    unit_root: u32,
    /// the field an escape unit is planned for, split or not: it sits next to other
    /// types' units in `_entities` (see `needs_alias`)
    unit_top: u32,
    extra_ids: FxMap<String, u32>,
    at_node: AtNode,
    chains: Chains,
    /// (escape, conditions above it) -> its copy under them, or for a list the conditions
    /// its escapes are under, see `keyless_conds`
    cond_copies: FxMap<(u32, u32), u32>,
    /// spots of units planned only to compare owners (see `unkeyed`)
    stashed: FxMap<u32, Vec<PlanningIssue>>,
    /// how many issues `root_cost` found planning a piece, by its root node, for when it's
    /// scored again from the memo
    root_issues: FxMap<u32, usize>,
    /// escapes recorded with no key: lifted onto their parent field (`lift`)
    keyless: usize,
    deep: DeepPass,
    planned: Planned,
    same_spread: FxSet<(u32, u32, u32)>,
    /// pieces whose only children are fragment spreads: if those fragments still print
    /// nothing once planning is done, the piece gets a `__typename` (`node {}` isn't valid)
    spread_only: Vec<u32>,
    /// (other subgraphs that could fetch the object, members left at a union field), see
    /// `child_scope`
    scopes: Vec<(Vec<SubgraphId>, Option<Vec<TypeId>>)>,
    narrow_memo: FxMap<(TypeId, SubgraphId, TypeId, TypeId), TypeId>,
    branch_memo: FxMap<u32, bool>,
    provs: Vec<&'s KeySel>,
    prov_ids: FxMap<usize, u32>,
    made: FetchMemos,
    root_memo: FxMap<SubgraphId, u32>,
    /// Subgraphs a root field can only come from: a root field with a choice goes to one
    root_need: Vec<SubgraphId>,
    possible: FxMap<(TypeId, SubgraphId), (u32, u32)>,
    possible_pool: Vec<TypeId>,
    /// keys to add once the selection being walked is done
    pending_keys: Vec<PendingKeySelection>,
    multi_q: Vec<(SelectionContext, Escape)>,
    /// keys to add where an escape is planned (`Escape::parked`)
    parked_keys: Vec<PendingKeySelection>,
    /// the escapes of the piece, unit or fragment being planned, moved to `escapes` when done
    recording: Vec<Escape>,
    tmp: Vec<TypeId>,
    mut_keys: Vec<MutationKey>,
    root_seq: RootSeq,
    /// (selection node, response key) -> unit planned there
    unit_keys: FxMap<(u32, u32), u32>,
    /// (entity fetch's plain path, type, response key) -> (unit, fetch): `unit_keys` across
    /// fetches, first pass only
    path_units: FxMap<(u32, TypeId, u32), (u32, u32)>,
    branches: Branches,
    /// unit whose escapes are being replayed
    cur_unit: u32,
    ctx_reads: ContextReads<'s>,
    /// a piece's root -> the context selections in it, only for pieces that have some
    context_pieces: FxMap<u32, ContextSet>,
    /// by field: it has @include/@skip and its response key is written elsewhere too
    cond_twins: Vec<bool>,
    /// where planner-added fields went whose names some sibling types type differently: see
    /// `check_apart`
    apart_at: Vec<u32>,
    /// the selection set the fields being added go in, through `... on` (NONE: where they go)
    apart_owner: u32,
    /// the selection set `walk_set` is in (`fetch_real` looks at the fields next to it)
    cur_set: u32,
    /// selecting only, keys for hops below included (a context selection:
    /// no `below_parent` comes after it, see `ctx_select`)
    sel_keys: bool,
    /// two fields that can't merge in one entity selection, and what entity fetches are keyed
    /// by because of it
    clash: Clashes,
    /// the @requires fetch being planned
    req: ReqSite,
    /// what fragment replay did, for the second pass
    replays: Replays,
    /// the `@defer` block being walked
    defer_walk: DeferWalk,
    /// When to give up (`query_planner.timeout`)
    deadline: Option<std::time::Instant>,
    /// `@defer` makes parts; off, a deferred fragment is planned like any other
    defer: bool,
    /// Past `deadline`: fields aren't walked anymore, and the plan is `TimedOut`
    late: bool,
}

/// Entity fetches are merged by response path alone, type conditions left
/// out: that's what keeps their number small. When that puts two fields that
/// can't merge (same response key, different field or arguments) into one
/// selection, the operation is planned again with type conditions kept in
/// those paths only. Costs a second pass, only for operations that need it.
pub fn plan<'s, 'o>(s: &'s Schema<'s>, op: &'o Op<'o>) -> Plan<'s, 'o> {
    plan_with(s, op, false)
}

/// `plan`, for a router with entity reuse on (`traffic_shaping.entity_reuse`):
/// an entity fetch right below a root fetch isn't moved into a later request
/// with fetches that could copy from it, so they can (`ReuseIndex::conflict`).
pub fn plan_with<'s, 'o>(s: &'s Schema<'s>, op: &'o Op<'o>, entity_reuse: bool) -> Plan<'s, 'o> {
    plan_by(s, op, entity_reuse, true, None)
}

/// `plan_with`, giving up at `deadline`: then the plan's only spot is `IssueKind::TimedOut`.
/// With `defer` off, a `... @defer` is planned like any fragment
pub fn plan_by<'s, 'o>(
    s: &'s Schema<'s>,
    op: &'o Op<'o>,
    entity_reuse: bool,
    defer: bool,
    deadline: Option<std::time::Instant>,
) -> Plan<'s, 'o> {
    let mut planner = Planner::new(s, op);
    planner.deadline = deadline;
    // no `defer` anywhere in the text: nothing to look for
    planner.defer = defer && op.src.contains("defer");
    let deferring = planner.defer;
    let plan = planner.build(entity_reuse);
    let failed = |spot: &PlanningIssue| spot.kind != IssueKind::TimedOut;
    // `@defer` is a hint: an operation only its deferred parts can't be planned for goes out
    // in one part
    if deferring && plan.spots.first().is_some_and(failed) {
        return plan_by(s, op, entity_reuse, false, deadline);
    }
    plan
}

impl<'s, 'o> Plan<'s, 'o> {
    fn new(s: &'s Schema<'s>, op: &'o Op<'o>) -> Self {
        Plan {
            s,
            op,
            defers: Vec::new(),
            defer_reads: Vec::new(),
            nodes: Vec::with_capacity(op.fields.len() * 16),
            fetches: Vec::new(),
            ctx_names: Vec::new(),
            variants: Vec::new(),
            paths: Paths::new(op.fields.len() * 2),
            spots: Vec::new(),
            stats: Stats::default(),
            conds: Vec::new(),
            reqf: Vec::new(),
            alias_seeds: Vec::new(),
            apart_tags: Vec::new(),
            extra_keys: Vec::new(),
            renames: Vec::new(),
            unit_objs: FxMap::default(),
            nones: Vec::new(),
            defer_nones: Vec::new(),
            alias_bits: alias_bits(s, op),
            keys_like_ours: op.keys.names.iter().any(|k| looks_generated(k)),
            defer_ifs: false,
            max_wave: 0,
        }
    }
}

impl<'s, 'o> Planner<'s, 'o> {
    fn new(s: &'s Schema<'s>, op: &'o Op<'o>) -> Self {
        Planner {
            plan: Plan::new(s, op),
            unit_keys: map_for(op.fields.len() * 6),
            path_units: FxMap::default(),
            sel_keys: false,
            ctx_reads: ContextReads::new(s, op),
            context_pieces: FxMap::default(),
            cur_unit: NONE,
            branches: Branches::default(),
            s,
            op,
            escapes: Vec::new(),
            apart_sigs: Vec::new(),
            req_ids: FxMap::default(),
            given_aliases: FxMap::default(),
            ensured: FxMap::default(),
            set_links: None,
            set_types: None,
            held: Vec::new(),
            hold: false,
            unit_root: NONE,
            unit_top: NONE,
            extra_ids: FxMap::default(),
            scopes: Vec::new(),
            narrow_memo: FxMap::default(),
            branch_memo: FxMap::default(),
            provs: Vec::new(),
            prov_ids: FxMap::default(),
            // sized from the operation: these grow with every replay
            at_node: AtNode(map_for(op.fields.len() * 12)),
            chains: Chains::default(),
            cond_copies: FxMap::default(),
            stashed: FxMap::default(),
            root_issues: FxMap::default(),
            keyless: 0,
            deep: DeepPass::Greedy,
            planned: Planned::default(),
            same_spread: FxSet::default(),
            spread_only: Vec::new(),
            made: FetchMemos::default(),
            root_memo: FxMap::default(),
            root_need: Vec::new(),
            possible: FxMap::default(),
            possible_pool: Vec::new(),
            pending_keys: Vec::new(),
            multi_q: Vec::new(),
            parked_keys: Vec::new(),
            recording: Vec::new(),
            tmp: Vec::new(),
            mut_keys: Vec::new(),
            root_seq: RootSeq::default(),
            cond_twins: cond_twins(op),
            apart_at: Vec::new(),
            apart_owner: NONE,
            cur_set: NONE,

            clash: Clashes::default(),
            req: ReqSite::default(),
            replays: Replays::for_op(op),
            defer_walk: DeferWalk::default(),
            deadline: None,
            defer: true,
            late: false,
        }
    }

    /// Past the deadline? Looks at the clock once every 1024 fields walked, so it costs a
    /// counter test; `late` stays on once it is
    #[inline]
    pub(super) fn out_of_time(&mut self) -> bool {
        self.late || (self.plan.stats.visited & 1023 == 0 && self.past_deadline())
    }

    /// `out_of_time` for the loops over escapes, which don't walk fields. What they leave out
    /// doesn't matter, the plan is thrown away
    #[inline]
    pub(super) fn step_out_of_time(&mut self) -> bool {
        self.steps_out_of_time(1)
    }

    /// `step_out_of_time` for the next `n` steps at once
    #[inline]
    pub(super) fn steps_out_of_time(&mut self, n: usize) -> bool {
        let before = self.plan.stats.steps;
        self.plan.stats.steps += n;
        self.late || (before / 1024 != self.plan.stats.steps / 1024 && self.past_deadline())
    }

    #[cold]
    #[inline(never)]
    pub(super) fn past_deadline(&mut self) -> bool {
        self.late = self
            .deadline
            .is_some_and(|d| std::time::Instant::now() >= d);
        self.late
    }

    /// What a planning that ran out of time gives: no fetches, one `TimedOut` spot
    #[cold]
    fn timed_out(mut self) -> Plan<'s, 'o> {
        self.plan.spots.clear();
        self.plan.spots.push(PlanningIssue {
            kind: IssueKind::TimedOut,
            ty: NONE,
            field: NONE,
        });
        self.plan
    }

    /// The whole of planning, in order
    fn build(mut self, entity_reuse: bool) -> Plan<'s, 'o> {
        // the deadline is checked as fields are walked and between the steps. Between the
        // steps only with fetches: one without (introspection) had nothing to plan, it isn't
        // timed. A walk that stopped left fields out, so that one always fails.
        let deadline = self.deadline.is_some();
        if !self.ctx_reads.is_empty() {
            self.mark_ctx_sets();
        }
        self.plan_root();
        if self.late || deadline && !self.plan.fetches.is_empty() && self.past_deadline() {
            return self.timed_out();
        }
        if self.clash.needs_second_pass() {
            self.again();
            if self.late || deadline && self.past_deadline() {
                return self.timed_out();
            }
        }
        for root in std::mem::take(&mut self.spread_only) {
            if self.prints_nothing(root) {
                self.ensure(root, self.s.typename, &KeySel::default());
            }
        }
        self.split_branches();
        if !self.apart_at.is_empty() {
            self.check_apart();
        }
        self.compute_waves();
        if deadline && !self.plan.fetches.is_empty() && self.past_deadline() {
            return self.timed_out();
        }
        self.join_same_place();
        self.delay_to_batch(entity_reuse);
        self.join_same_place();
        if deadline && !self.plan.fetches.is_empty() && self.past_deadline() {
            return self.timed_out();
        }
        if !self.ctx_reads.is_empty() {
            self.plan.name_contexts();
        }
        self.plan
    }
}

/// Every field name in `sel`, at any depth
pub(super) fn key_sel_names(sel: &KeySel, out: &mut Vec<u32>) {
    for (n, sub) in sel.fields.iter().chain(&sel.on) {
        out.push(*n);
        key_sel_names(sub, out);
    }
}

/// Names written as an alias of another field (or with arguments) where the planner may add
/// a field of that name too (`Schema::may_add`), as bits by name id.
fn alias_bits(s: &Schema, op: &Op) -> Vec<u64> {
    let mut out = Vec::new();
    let mut parents: Option<Vec<TypeId>> = None;
    for (i, f) in op.fields.iter().enumerate() {
        // `x(a: 1)` takes key `x` too: an added `x` without them can't merge with it
        let key = op.text(f.alias.unwrap_or(f.name_span));
        if key == op.text(f.name_span) && f.args.0 == f.args.1 {
            continue;
        }
        let Some(n) = s.names.get(key) else { continue };
        // the planner adds `__typename` anywhere, and the executor reads the type from it
        if n == s.typename {
            set_bit(&mut out, n);
            continue;
        }
        if !s.may_add_somewhere(n) {
            continue; // most names: no key or @requires has them, no walk needed
        }
        let parent = parents.get_or_insert_with(|| parent_types(s, op))[i];
        if !s.may_add(n, parent) {
            continue;
        }
        set_bit(&mut out, n);
    }
    out
}

/// Per written field: the type of the selection set it's in (NONE when we can't tell).
/// Under a type condition (at any depth) it's NONE too: other types' fields sit next to it in
/// the response (`...on A { id: name } ...on User { id }`), so the condition alone says too little.
fn parent_types(s: &Schema, op: &Op) -> Vec<TypeId> {
    let mut out = vec![NONE; op.fields.len()];
    let root = if op.mutation {
        s.mutation
    } else if op.subscription {
        s.subscription
    } else {
        s.query
    };
    let mut todo = vec![(op.root, root, false)];
    for fr in &op.frags {
        todo.push((
            fr.set,
            s.type_by_name(op.text(fr.cond)).unwrap_or(NONE),
            true,
        ));
    }
    while let Some((set, ty, cond)) = todo.pop() {
        let (a, b) = op.sets[set as usize];
        for item in &op.items[a as usize..b as usize] {
            match *item {
                Sel::Field(f) => {
                    out[f as usize] = if cond { NONE } else { ty };
                    let fl = &op.fields[f as usize];
                    if fl.set != NONE {
                        let ret = s
                            .field(ty, fl.name)
                            .filter(|_| ty != NONE)
                            .map_or(NONE, |fd| s.fields[fd as usize].ret);
                        // still unsure below: `...on A { box { id: text } }` and
                        // `...on B { box { id } }` share the `box` response object
                        todo.push((fl.set, ret, cond));
                    }
                }
                Sel::Inline(i) => {
                    let inl = &op.inlines[i as usize];
                    let t = inl
                        .cond
                        .map_or(ty, |c| s.type_by_name(op.text(c)).unwrap_or(NONE));
                    todo.push((inl.set, t, cond || inl.cond.is_some_and(|_| t != ty)));
                }
                Sel::Spread(_) => {} // the fragment's own set, from its type condition
            }
        }
    }
    out
}

/// Fields with @include/@skip whose response key another written field takes too.
fn cond_twins(op: &Op) -> Vec<bool> {
    if op.fields.iter().all(|f| f.dirs.0 == f.dirs.1) {
        return Vec::new();
    }
    // key -> its first sig, and whether another sig takes it too
    let mut by_key: FxMap<u32, (u32, bool)> = FxMap::default();
    for f in &op.fields {
        let e = by_key.entry(f.key).or_insert((f.field_signature, false));
        e.1 |= e.0 != f.field_signature;
    }
    op.fields
        .iter()
        .map(|f| f.dirs.0 != f.dirs.1 && by_key[&f.key].1)
        .collect()
}

/// The `@include` / `@skip` directives in `d`, one span each.
pub(crate) fn cond_dirs(op: &Op, d: Span) -> Vec<Span> {
    let base = d.0;
    cond_dir_ranges(op.text(d))
        .into_iter()
        .map(|(a, b)| (base + a as u32, base + b as u32))
        .collect()
}

/// Byte ranges of the `@include` / `@skip` directives in `text`, read token by token: comments,
/// commas and strings anywhere in them are fine, and `@includeIf` isn't one.
pub(crate) fn cond_dir_ranges(text: &str) -> Vec<(usize, usize)> {
    use graphql_tools::lex::{Lex, Tk};
    let mut lx = Lex::new(text);
    let mut out = Vec::new();
    while lx.tk != Tk::Eof {
        if lx.tk != Tk::Punct(b'@') {
            lx.bump();
            continue;
        }
        let start = lx.start;
        lx.bump();
        let cond = lx.is("include") || lx.is("skip");
        lx.bump();
        if lx.tk == Tk::Punct(b'(') {
            lx.skip_group();
        }
        if cond {
            out.push((start, lx.prev_end()));
        }
    }
    out
}

/// A set that's most often tiny: no allocation up to 16 entries
struct SmallSet<K> {
    first: smallvec::SmallVec<[K; 16]>,
    rest: FxSet<K>,
}

impl<K: Copy + Eq + std::hash::Hash> SmallSet<K> {
    fn new() -> Self {
        SmallSet {
            first: smallvec::SmallVec::new(),
            rest: FxSet::default(),
        }
    }

    fn len(&self) -> usize {
        self.first.len() + self.rest.len()
    }

    /// Adds `k`. Wasn't it in yet?
    fn insert(&mut self, k: K) -> bool {
        if self.first.contains(&k) {
            return false;
        }
        if self.first.len() < 16 {
            self.first.push(k);
            return true;
        }
        self.rest.insert(k)
    }
}

pub(super) type FxSet<K> = std::collections::HashSet<K, std::hash::BuildHasherDefault<FxHasher>>;

fn map_for<K, V>(n: usize) -> FxMap<K, V> {
    FxMap::with_capacity_and_hasher(n, Default::default())
}

impl<'s, 'o> Planner<'s, 'o> {
    fn append_node(&mut self, parent: u32, kind: SelectionKind) -> u32 {
        let id = self.plan.nodes.len() as u32;
        self.plan.nodes.push(SelectionNode {
            kind,
            first_child: NONE,
            last_child: NONE,
            next_sibling: NONE,
        });
        if parent == NONE {
            return id;
        }
        let last = self.plan.nodes[parent as usize].last_child;
        if last == NONE {
            self.plan.nodes[parent as usize].first_child = id;
        } else {
            self.plan.nodes[last as usize].next_sibling = id;
        }
        self.plan.nodes[parent as usize].last_child = id;
        id
    }

    // in the hottest loops, where the compiler inlines it or not depending on what else is there
    #[inline(always)]
    fn get_or_append_child(&mut self, parent: u32, kind: SelectionKind) -> u32 {
        let mut child_id = self.plan.nodes[parent as usize].first_child;
        while child_id != NONE {
            if self.plan.nodes[child_id as usize].kind == kind {
                return child_id;
            }
            child_id = self.plan.nodes[child_id as usize].next_sibling;
        }
        self.append_node(parent, kind)
    }

    fn record_issue(&mut self, kind: IssueKind, ty: TypeId, field: u32) {
        // the second pass can meet the same spot again
        if self.plan.stats.second_pass
            && self
                .plan
                .spots
                .iter()
                .any(|x| x.kind == kind && x.ty == ty && x.field == field)
        {
            return;
        }
        self.plan.spots.push(PlanningIssue { kind, ty, field });
    }
}

pub struct Children<'a> {
    nodes: &'a [SelectionNode],
    cur: u32,
}

impl Iterator for Children<'_> {
    type Item = u32;
    fn next(&mut self) -> Option<u32> {
        if self.cur == NONE {
            return None;
        }
        let c = self.cur;
        self.cur = self.nodes[c as usize].next_sibling;
        Some(c)
    }
}

impl<'s, 'o> Plan<'s, 'o> {
    pub fn children(&self, n: u32) -> Children<'_> {
        Children {
            nodes: &self.nodes,
            cur: self.nodes[n as usize].first_child,
        }
    }

    /// Name of the variable carrying @fromContext value `k` of fetch `f`: `__context_<n>`
    /// (worked out once by `name_contexts`; empty if there is none)
    #[cold]
    pub fn ctx_name(&self, f: u32, k: usize) -> String {
        self.ctx_names
            .get(f as usize)
            .and_then(|names| names.get(k))
            .cloned()
            .unwrap_or_default()
    }

    /// Names the @fromContext values of every fetch, once the fetches are final. One number
    /// per (field, argument, ancestor, depth of the fetch), counted over the fetches in order
    /// and skipping names the operation already declares. Copies at other depths below the
    /// same ancestor are other entities, their values can differ.
    #[cold]
    fn name_contexts(&mut self) {
        #[derive(Hash, PartialEq, Eq)]
        struct ContextKey {
            field: u32,
            argument: u32,
            ancestor: u32,
            depth: u32,
        }
        let mut names = FxMap::default();
        self.ctx_names.reserve(self.fetches.len());
        for fetch in &self.fetches {
            let depth = self.paths.depth(fetch.path) as u32;
            let mut variables = Vec::with_capacity(fetch.ctx.len());
            for &(field, argument, ancestor) in &fetch.ctx {
                let key = ContextKey {
                    field,
                    argument,
                    ancestor,
                    depth,
                };
                let next = names.len() as u32;
                let k = *names.entry(key).or_insert(next);
                variables.push(format!("__context_{}", self.op.free_var("__context_", k)));
            }
            self.ctx_names.push(variables);
        }
    }

    /// The representations variable of a one-alias entity request: `representations`, or a
    /// batch name when the operation declares `$representations` itself
    pub fn reps_name(&self) -> std::borrow::Cow<'static, str> {
        if self.op.declares("representations") {
            return self.batch_reps_name(0).into();
        }
        "representations".into()
    }

    /// Name of the representations variable of alias `i` in a batched entity request:
    /// `__batch_reps_<n>`, the `i`-th such name the operation doesn't declare itself.
    pub fn batch_reps_name(&self, i: usize) -> String {
        let n = self.op.free_var("__batch_reps_", i as u32);
        format!("__batch_reps_{n}")
    }

    /// The operation's root type.
    pub fn root_ty(&self) -> TypeId {
        let s = self.s;
        if self.op.mutation {
            s.mutation
        } else if self.op.subscription {
            s.subscription
        } else {
            s.query
        }
    }

    /// Was a `... @defer(if: $v)` walked both ways (`defer_if`)?
    pub fn has_defer_if(&self) -> bool {
        self.defer_ifs
    }

    /// Type at a response path, from the operation's fields.
    pub fn path_type(&self, p: u32) -> TypeId {
        if p == 0 {
            return self.root_ty();
        }
        let (parent, key, _, on) = self.paths.nodes[p as usize];
        let pt = if on != NONE {
            on
        } else {
            self.path_type(parent)
        };
        if pt == NONE || key >= EXTRA_KEY {
            return NONE;
        }
        let s = self.s;
        let on = |t: TypeId| {
            let mut written = self.op.fields.iter().filter(|f| f.key == key);
            let fd = written.find_map(|f| s.field(t, f.name))?;
            Some(s.fields[fd as usize].ret)
        };
        if let Some(t) = on(pt) {
            return t;
        }
        // written under a type condition the path doesn't carry: the type its members agree on
        let mut members = s.possible_all(pt).iter().filter_map(|&t| on(t));
        let first = members.next().unwrap_or(NONE);
        if members.all(|t| t == first) {
            first
        } else {
            NONE
        }
    }
}
