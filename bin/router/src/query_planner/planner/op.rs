// The operation in the planner's flat tables, built from the parsed document (`doc`): the query
// as written, no inlining.

use super::doc::{self, Def, Doc, OpKind};
use super::lex::{FxMap, Interner, Lex, Tk};
use super::schema::{Schema, NONE};

#[derive(Clone, Copy, Debug)]
pub enum Sel {
    Field(u32),
    Inline(u32),
    Spread(u32),
}

pub type Span = (u32, u32);

pub struct Field {
    /// schema name id (NONE if the schema doesn't know the name)
    pub name: u32,
    /// response key, op-local id
    pub key: u32,
    pub alias: Option<Span>,
    pub name_span: Span,
    pub args: Span,
    pub dirs: Span,
    pub set: u32,
    /// same id = same alias, name, arguments and directives (as written)
    pub field_signature: u32,
    /// same id = same field including its whole sub-selection (as written)
    pub subtree_signature: u32,
}

pub struct Inline {
    pub cond: Option<Span>,
    pub dirs: Span,
    pub set: u32,
}

pub struct Spread {
    pub frag: u32,
    pub dirs: Span,
}

pub struct Frag {
    pub name: Span,
    pub cond: Span,
    pub set: u32,
}

pub struct Op<'a> {
    pub src: &'a str,
    pub mutation: bool,
    pub subscription: bool,
    pub keys: Interner<'a>,
    pub sigs: Interner<'a>,
    /// content id per selection set (hash-consed)
    pub set_sig: Vec<u32>,
    pub root: u32,
    pub sets: Vec<(u32, u32)>,
    pub items: Vec<Sel>,
    pub fields: Vec<Field>,
    pub inlines: Vec<Inline>,
    pub spreads: Vec<Spread>,
    pub frags: Vec<Frag>,
    /// (variable name, definition text)
    pub vars: Vec<(Span, Span)>,
    /// Written fields the request may not see, see `mask_written`: the planner leaves them
    /// out, the client gets them as null. Empty when there are none.
    pub masked: Vec<bool>,
}

impl<'a> Op<'a> {
    pub fn text(&self, s: Span) -> &'a str {
        &self.src[s.0 as usize..s.1 as usize]
    }
    pub fn set(&self, set: u32) -> &[Sel] {
        if set == NONE {
            return &[];
        }
        let (a, b) = self.sets[set as usize];
        &self.items[a as usize..b as usize]
    }
    pub fn masked(&self, fid: u32) -> bool {
        self.masked.get(fid as usize).copied().unwrap_or(false)
    }
    /// How many fields are written in the source (fragment bodies once).
    pub fn written_fields(&self) -> usize {
        self.fields.len()
    }
}

pub fn parse<'a>(src: &'a str, schema: &Schema) -> Result<Op<'a>, String> {
    parse_named(src, schema, None)
}

/// `parse`, for a document with several operations: the one called `name`, the others skipped
pub fn parse_named<'a>(
    src: &'a str,
    schema: &Schema,
    name: Option<&str>,
) -> Result<Op<'a>, String> {
    Ok(from_doc(
        &doc::parse(src).map_err(|e| e.to_string())?,
        schema,
        name,
    )?)
}

/// Why a parsed document has no operation for the planner. Validation rules all of these out,
/// so the router only sees them when a plugin skipped it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpError {
    UnknownFragment(String),
    /// Several operations called `name` (or several and no name)
    SeveralOperations(Option<String>),
    NoOperation,
}

impl OpError {
    /// The validation rule that catches it
    pub fn rule(&self) -> &'static str {
        match self {
            OpError::UnknownFragment(_) => "KnownFragmentNames",
            OpError::SeveralOperations(Some(_)) => "UniqueOperationNames",
            OpError::SeveralOperations(None) => "LoneAnonymousOperation",
            OpError::NoOperation => "ExecutableDefinitions",
        }
    }
}

impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpError::UnknownFragment(name) => write!(f, "Unknown fragment \"{name}\"."),
            OpError::SeveralOperations(Some(name)) => {
                write!(f, "There can be only one operation named \"{name}\".")
            }
            OpError::SeveralOperations(None) => {
                f.write_str("This anonymous operation must be the only defined operation.")
            }
            OpError::NoOperation => {
                f.write_str("An operation was expected, but none were present.")
            }
        }
    }
}

impl From<OpError> for String {
    fn from(e: OpError) -> String {
        e.to_string()
    }
}

/// The operation called `name` (the only one, without a name) of a parsed document, in the
/// planner's tables
pub fn from_doc<'a>(doc: &Doc<'a>, schema: &Schema, name: Option<&str>) -> Result<Op<'a>, OpError> {
    let src = doc.src;
    let mut op = Op {
        src,
        mutation: false,
        subscription: false,
        keys: Interner::default(),
        sigs: Interner::default(),
        set_sig: Vec::new(),
        root: NONE,
        sets: Vec::new(),
        items: Vec::new(),
        fields: Vec::new(),
        inlines: Vec::new(),
        spreads: Vec::new(),
        frags: Vec::new(),
        vars: Vec::new(),
        masked: Vec::new(),
    };
    let mut b = Build {
        schema,
        doc,
        stack: Vec::new(),
        cons: FxMap::default(),
        small: FxMap::default(),
        spread_names: Vec::new(),
        written: FxMap::default(),
        scratch: String::new(),
        arg_starts: Vec::new(),
    };
    for &def in &doc.defs {
        let o = match def {
            Def::Frag(i) => {
                let f = &doc.frags[i as usize];
                let set = b.set(f.set, &mut op);
                op.frags.push(Frag {
                    name: span_of(src, f.name),
                    cond: span_of(src, f.cond),
                    set,
                });
                continue;
            }
            Def::Op(i) => &doc.ops[i as usize],
        };
        if name.is_some() && o.name != name {
            continue;
        }
        if op.root != NONE {
            return Err(OpError::SeveralOperations(name.map(str::to_string)));
        }
        op.mutation = o.kind == OpKind::Mutation;
        op.subscription = o.kind == OpKind::Subscription;
        op.vars.extend(
            doc.vars(o.vars)
                .iter()
                .map(|v| (span_of(src, v.name), v.span)),
        );
        op.root = b.set(o.set, &mut op);
    }
    for (i, name) in b.spread_names.iter().enumerate() {
        let f = doc
            .frags
            .iter()
            .rposition(|f| f.name == *name)
            .ok_or_else(|| OpError::UnknownFragment(name.to_string()))?;
        op.spreads[i].frag = f as u32;
    }
    if op.root == NONE {
        return Err(OpError::NoOperation);
    }
    Ok(op)
}

/// Where `s`, a slice of `src`, sits in it
fn span_of(src: &str, s: &str) -> Span {
    let at = (s.as_ptr() as usize - src.as_ptr() as usize) as u32;
    (at, at + s.len() as u32)
}

struct Build<'s, 'd, 'a> {
    schema: &'s Schema<'s>,
    doc: &'d Doc<'a>,
    stack: Vec<(Sel, u64)>,
    cons: FxMap<Vec<u64>, u32>,
    /// `cons` for fields and inline fragments, keyed without an allocation. Ids are shared
    /// with `cons`.
    small: FxMap<[u64; 3], u32>,
    spread_names: Vec<&'a str>,
    /// Signature texts written with separators or arguments out of order, the way they'd be
    /// written plain, to the first text written that way
    written: FxMap<Box<str>, &'a str>,
    scratch: String,
    arg_starts: Vec<(usize, usize)>,
}

impl<'a> Build<'_, '_, 'a> {
    fn set(&mut self, r: doc::Range, op: &mut Op<'a>) -> u32 {
        let mark = self.stack.len();
        for &sel in self.doc.set(r) {
            let sel = self.selection(sel, op);
            let dirs = match sel.0 {
                Sel::Field(i) => op.fields[i as usize].dirs,
                Sel::Inline(i) => op.inlines[i as usize].dirs,
                Sel::Spread(i) => op.spreads[i as usize].dirs,
            };
            if dirs.0 != dirs.1 && never(op.text(dirs)) {
                continue; // `@skip(if: true)` / `@include(if: false)`: not there at all
            }
            self.stack.push(sel);
        }
        let start = op.items.len() as u32;
        let codes: Vec<u64> = self.stack[mark..].iter().map(|x| x.1).collect();
        op.items.extend(self.stack.drain(mark..).map(|x| x.0));
        op.sets.push((start, op.items.len() as u32));
        let sig = self.cons(codes);
        op.set_sig.push(sig);
        op.sets.len() as u32 - 1
    }

    fn cons(&mut self, v: Vec<u64>) -> u32 {
        let n = (self.cons.len() + self.small.len()) as u32;
        *self.cons.entry(v).or_insert(n)
    }

    fn cons3(&mut self, k: [u64; 3]) -> u32 {
        let n = (self.cons.len() + self.small.len()) as u32;
        *self.small.entry(k).or_insert(n)
    }

    /// The signature of `raw`, the same for texts that only differ in whitespace, commas,
    /// comments or, with `args` (where its `(...)` sits in `raw`), argument order
    /// `like`: what `raw` is compared as, when a router-only directive in it is left out
    fn sig(
        &mut self,
        op: &mut Op<'a>,
        raw: &'a str,
        args: Option<(usize, usize)>,
        like: Option<&str>,
    ) -> u32 {
        // `\` or `"""`: a string can be written other ways too
        let plain = like.is_none()
            && args.is_none()
            && !raw
                .bytes()
                .any(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b',' | b'#' | b'\\' | 0xEF))
            && !raw.contains("\"\"\"");
        // a text with no separators is already written the one way (0xEF: a BOM maybe,
        // which the lexer skips like whitespace)
        if plain {
            let raw = match self.written.get(raw) {
                Some(&first) => first,
                None => raw,
            };
            return op.sigs.intern(raw);
        }
        let mut out = std::mem::take(&mut self.scratch);
        out.clear();
        canonical(&mut out, like.unwrap_or(raw), args, &mut self.arg_starts);
        let id = if let Some(&first) = self.written.get(out.as_str()) {
            op.sigs.intern(first)
        } else if let Some(id) = op.sigs.get(&out) {
            id
        } else {
            self.written.insert(out.as_str().into(), raw);
            op.sigs.intern(raw)
        };
        self.scratch = out;
        id
    }

    fn selection(&mut self, sel: doc::Sel, op: &mut Op<'a>) -> (Sel, u64) {
        let src = op.src;
        match sel {
            doc::Sel::Spread(i) => {
                let s = &self.doc.spreads[i as usize];
                let name = span_of(src, s.name);
                let dirs = drop_always(src, s.dirs_span);
                let end = if dirs.0 == dirs.1 { name.1 } else { dirs.1 };
                let like = cut_gap(src, name.1, dirs);
                let raw = &src[name.0 as usize..end as usize];
                let code = 3 << 60 | self.sig(op, raw, None, like.as_deref()) as u64;
                self.spread_names.push(s.name);
                op.spreads.push(Spread { frag: NONE, dirs });
                (Sel::Spread(op.spreads.len() as u32 - 1), code)
            }
            doc::Sel::Inline(i) => {
                let inl = &self.doc.inlines[i as usize];
                let cond = inl.cond.map(|c| span_of(src, c));
                let dirs = drop_always(src, inl.dirs_span);
                let set = self.set(inl.set, op);
                let c = op.sigs.intern(inl.cond.unwrap_or("")) as u64;
                let d = self.sig(op, op.text(dirs), None, None) as u64;
                let code = 2 << 60 | self.cons3([c, d, op.set_sig[set as usize] as u64]) as u64;
                op.inlines.push(Inline { cond, dirs, set });
                (Sel::Inline(op.inlines.len() as u32 - 1), code)
            }
            doc::Sel::Field(i) => self.field(i, op),
        }
    }

    fn field(&mut self, i: u32, op: &mut Op<'a>) -> (Sel, u64) {
        let src = op.src;
        let f = &self.doc.fields[i as usize];
        let name_span = span_of(src, f.name);
        // `id: id` is just `id`
        let alias = f.alias.filter(|&a| a != f.name).map(|a| span_of(src, a));
        let first = alias.unwrap_or(name_span);
        let (args, dirs) = (f.args_span, drop_always(src, f.dirs_span));
        // a field always has a selection set range when it has a sub-selection, never (0, 0)
        let set = if f.set == (0, 0) {
            NONE
        } else {
            self.set(f.set, op)
        };
        let key = op.keys.intern(f.alias.unwrap_or(f.name));
        let end = [name_span, args, dirs]
            .iter()
            .filter(|s| s.0 != s.1)
            .map(|s| s.1)
            .max()
            .unwrap_or(name_span.1);
        // more than one argument, or an input object: the order of their fields doesn't
        // matter either
        let sorted = (f.args.1 - f.args.0 > 1
            || src[args.0 as usize..args.1 as usize].contains('{'))
        .then(|| {
            let at = first.0 as usize;
            (args.0 as usize - at, args.1 as usize - at)
        });
        let like = cut_gap(src, name_span.1.max(args.1), dirs).map(|d| {
            format!(
                "{}{d}",
                &src[first.0 as usize..name_span.1.max(args.1) as usize]
            )
        });
        let sig = self.sig(
            op,
            &src[first.0 as usize..end as usize],
            sorted,
            like.as_deref(),
        );
        let name = self.schema.names.get(f.name).unwrap_or(NONE);
        let sub = if set == NONE {
            u64::MAX
        } else {
            op.set_sig[set as usize] as u64
        };
        // the tag keeps a field's key apart from an inline fragment's
        let full = self.cons3([1 << 60 | sig as u64, sub, 0]);
        op.fields.push(Field {
            name,
            key,
            alias,
            name_span,
            args,
            dirs,
            set,
            field_signature: sig,
            subtree_signature: full,
        });
        (
            Sel::Field(op.fields.len() as u32 - 1),
            1 << 60 | full as u64,
        )
    }
}

/// `a` and `b` are the same tokens: they differ in whitespace, commas or comments at most
pub(crate) fn same_tokens(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (mut x, mut y, mut scratch) = (String::new(), String::new(), Vec::new());
    canonical(&mut x, a, None, &mut scratch);
    canonical(&mut y, b, None, &mut scratch);
    x == y
}

/// `raw`'s tokens, a space only between two words or two strings, and with `args` (where its
/// `(...)` sits in `raw`) the arguments and input object fields sorted by name. `entries` is a
/// scratch list.
fn canonical(
    out: &mut String,
    raw: &str,
    args: Option<(usize, usize)>,
    entries: &mut Vec<(usize, usize)>,
) {
    let mut last = Gap::Punct;
    let Some((a, b)) = args else {
        push_tokens(out, raw, &mut last);
        return;
    };
    push_tokens(out, &raw[..a], &mut last);
    out.push('(');
    push_entries(out, &raw[a + 1..b - 1], entries);
    out.push(')');
    last = Gap::Punct;
    push_tokens(out, &raw[b..], &mut last);
}

/// `name: value` entries (arguments or object fields) sorted by name, objects inside the values
/// sorted too. Lists keep their order.
fn push_entries(out: &mut String, inner: &str, entries: &mut Vec<(usize, usize)>) {
    // where each entry starts: a name followed by `:` right inside the brackets
    let base = entries.len();
    let mut lx = Lex::new(inner);
    let (mut depth, mut prev) = (0u32, 0);
    while lx.tk != Tk::Eof {
        match lx.tk {
            Tk::P(b'(' | b'[' | b'{') => depth += 1,
            Tk::P(b')' | b']' | b'}') => depth = depth.saturating_sub(1),
            Tk::P(b':') if depth == 0 => entries.push((prev, inner.len())),
            _ => {}
        }
        prev = lx.start;
        lx.bump();
    }
    // each entry ends where the next one starts
    for i in base + 1..entries.len() {
        entries[i - 1].1 = entries[i].0;
    }
    let name = |s: usize| Lex::new(&inner[s..]).text();
    entries[base..].sort_by(|x, y| name(x.0).cmp(name(y.0)));
    // the nested calls push past `end` and truncate back, so indexing stays valid
    let end = entries.len();
    for i in base..end {
        // each entry starts fresh, so the last word of one can't glue to the next's name
        // (`a:$x yz:$n` isn't `a:$xy z:$n`)
        if i > base {
            out.push(' ');
        }
        let (s, e) = entries[i];
        push_value(out, &inner[s..e], entries);
    }
    entries.truncate(base);
}

/// The tokens of `text`, input objects in it with their fields sorted
fn push_value(out: &mut String, text: &str, entries: &mut Vec<(usize, usize)>) {
    let mut lx = Lex::new(text);
    let mut last = Gap::Punct;
    while lx.tk != Tk::Eof {
        if lx.tk != Tk::P(b'{') {
            push_token(out, &text[lx.start..lx.end], lx.tk, &mut last);
            lx.bump();
            continue;
        }
        let open = lx.end;
        let mut depth = 0u32;
        loop {
            match lx.tk {
                Tk::P(b'(' | b'[' | b'{') => depth += 1,
                Tk::P(b')' | b']' | b'}') => depth -= 1,
                Tk::Eof => return,
                _ => {}
            }
            if depth == 0 {
                break;
            }
            lx.bump();
        }
        out.push('{');
        push_entries(out, &text[open..lx.start], entries);
        out.push('}');
        last = Gap::Punct;
        lx.bump();
    }
}

/// What the last token was, for whether the next needs a space before it
#[derive(PartialEq)]
enum Gap {
    Punct,
    Word,
    Str,
}

/// The tokens of `text`, a space only between two words or two strings
fn push_tokens(out: &mut String, text: &str, last: &mut Gap) {
    let mut lx = Lex::new(text);
    while lx.tk != Tk::Eof {
        push_token(out, &text[lx.start..lx.end], lx.tk, last);
        lx.bump();
    }
}

/// One token. Two words, or two strings (`"" "a" ""` isn't `"""a"""`), get a space between
/// them so they don't glue into something else.
fn push_token(out: &mut String, token: &str, tk: Tk, last: &mut Gap) {
    let gap = match tk {
        Tk::Name | Tk::Num => Gap::Word,
        Tk::Str => Gap::Str,
        _ => Gap::Punct,
    };
    if gap != Gap::Punct && gap == *last {
        out.push(' ');
    }
    // `"""a"""` and `"\u0061"` are `"a"`
    match tk {
        Tk::Str => match super::plan::canonical_string(token) {
            Some(v) => out.push_str(&v),
            None => out.push_str(token),
        },
        _ => out.push_str(token),
    }
    *last = gap;
}

/// Directives that leave the selection out whatever the variables.
fn never(dirs: &str) -> bool {
    use super::cond::{parse_dir, Value};
    let mut vars: Vec<(bool, &str)> = Vec::new();
    for (a, b) in super::plan::cond_dir_ranges(dirs) {
        match parse_dir(&dirs[a..b]) {
            // `@skip(if: true)` / `@include(if: false)`
            Some((include, Value::Lit(v))) if v != include => return true,
            // `@include(if: $x) @skip(if: $x)`: off either way
            Some((include, Value::Var(v))) => {
                if vars.contains(&(!include, v)) {
                    return true;
                }
                vars.push((include, v));
            }
            _ => {}
        }
    }
    false
}

/// Only `@include(if: true)` / `@skip(if: false)`: always there, just like without. Directives
/// only the router knows (all but `@include`, `@skip`, `@defer`) never reach a subgraph, so the
/// span is cut down to the others. Done before the selection's signature is taken, so it matches
/// the same selection written bare.
fn drop_always(src: &str, dirs: Span) -> Span {
    let dirs = plan_dirs(src, dirs);
    if dirs.0 == dirs.1 || !always(&src[dirs.0 as usize..dirs.1 as usize]) {
        return dirs;
    }
    (dirs.0, dirs.0)
}

/// ` <dirs>`, when something other than blanks sits between `from` (where the selection's name
/// or arguments end) and `dirs`: directives `plan_dirs` cut off, left out of the signature
fn cut_gap(src: &str, from: u32, dirs: Span) -> Option<String> {
    if dirs.0 == dirs.1 {
        return None;
    }
    let gap = &src[from as usize..dirs.0 as usize];
    gap.bytes()
        .any(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b','))
        .then(|| format!(" {}", &src[dirs.0 as usize..dirs.1 as usize]))
}

/// `dirs` from its first `@include` / `@skip` / `@defer` to its last one.
/// ponytail: a router-only directive between two of them stays in the span (and the signature),
/// cut it out of the text if that shows up
fn plan_dirs(src: &str, dirs: Span) -> Span {
    if dirs.0 == dirs.1 {
        return dirs;
    }
    let text = &src[dirs.0 as usize..dirs.1 as usize];
    let mut lx = Lex::new(text);
    let mut kept: Option<(usize, usize)> = None;
    while lx.tk != Tk::Eof {
        if lx.tk != Tk::P(b'@') {
            lx.bump();
            continue;
        }
        let start = lx.start;
        lx.bump();
        let plan = lx.is("include") || lx.is("skip") || lx.is("defer");
        lx.bump();
        if lx.tk == Tk::P(b'(') {
            lx.skip_group();
        }
        if plan {
            kept = Some((kept.map_or(start, |k| k.0), lx.prev_end()));
        }
    }
    kept.map_or((dirs.0, dirs.0), |(a, b)| {
        (dirs.0 + a as u32, dirs.0 + b as u32)
    })
}

/// Nothing but `@include(if: true)` / `@skip(if: false)` in `dirs`
fn always(dirs: &str) -> bool {
    use super::cond::{parse_dir, Value};
    let ranges = super::plan::cond_dir_ranges(dirs);
    let mut rest = 0;
    for &(a, b) in &ranges {
        if !blank(&dirs[rest..a]) {
            return false;
        }
        rest = b;
        match parse_dir(&dirs[a..b]) {
            Some((include, Value::Lit(v))) if v == include => {}
            _ => return false,
        }
    }
    !ranges.is_empty() && blank(&dirs[rest..])
}

/// Only whitespace, commas and comments: the lexer sees no token
pub(crate) fn blank(s: &str) -> bool {
    graphql_tools::lex::Lex::new(s).tk == graphql_tools::lex::Tk::Eof
}

/// Adds the written fields `rejected` (indexes into `doc`'s field table, `op` built from `doc`)
/// to `op.masked`. A field and its `op` twin sit at the same place in the text.
pub fn mask_written(op: &mut Op, doc: &Doc, rejected: &[u32]) {
    let at: FxMap<u32, u32> = (0..op.fields.len() as u32)
        .map(|fid| (op.fields[fid as usize].name_span.0, fid))
        .collect();
    op.masked.resize(op.fields.len(), false);
    for &i in rejected {
        let Some(field) = doc.fields.get(i as usize) else {
            continue;
        };
        if let Some(&fid) = at.get(&span_of(op.src, field.name).0) {
            op.masked[fid as usize] = true;
        }
    }
    resign_masked(op);
}

/// Signatures were taken before the mask. A masked field and everything above it get fresh
/// ones, so `a: me { email }` and a masked `b: me { email }` aren't planned as the same piece.
/// Spreads keep theirs: a fragment body is masked the same for every spread.
#[cold]
fn resign_masked(op: &mut Op) {
    // the set each field / inline fragment is written in, and who owns each set
    let mut field_in = vec![NONE; op.fields.len()];
    let mut inline_in = vec![NONE; op.inlines.len()];
    for set in 0..op.sets.len() as u32 {
        for sel in op.set(set) {
            match *sel {
                Sel::Field(f) => field_in[f as usize] = set,
                Sel::Inline(i) => inline_in[i as usize] = set,
                Sel::Spread(_) => {}
            }
        }
    }
    let mut owner = vec![None; op.sets.len()];
    for (fid, f) in op.fields.iter().enumerate() {
        if f.set != NONE {
            owner[f.set as usize] = Some(Sel::Field(fid as u32));
        }
    }
    for (i, inl) in op.inlines.iter().enumerate() {
        owner[inl.set as usize] = Some(Sel::Inline(i as u32));
    }
    let fields = op.fields.iter().map(|f| f.subtree_signature);
    let mut next = op.set_sig.iter().copied().chain(fields).max().unwrap_or(0) + 1;
    let mut done = vec![false; op.sets.len()];
    for fid in 0..op.fields.len() {
        if !op.masked[fid] {
            continue;
        }
        op.fields[fid].subtree_signature = next;
        next += 1;
        let mut set = field_in[fid];
        while set != NONE && !done[set as usize] {
            done[set as usize] = true;
            op.set_sig[set as usize] = next;
            next += 1;
            set = match owner[set as usize] {
                Some(Sel::Field(f)) => {
                    op.fields[f as usize].subtree_signature = next;
                    next += 1;
                    field_in[f as usize]
                }
                Some(Sel::Inline(i)) => inline_in[i as usize],
                _ => NONE,
            };
        }
    }
}
