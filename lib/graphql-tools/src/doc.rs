// The one parser for operations. Keeps everything validation looks at: every operation and
// fragment, parsed argument values, directives, variable definitions with types and defaults.
// Positions are byte offsets of the token graphql-tools reports for each node, turned into
// line and column only when an error comes out. The planner builds its tables from it too
// (`op::from_doc`), reading arguments and directives as the text spans kept here.

use crate::lex::{Lex, Tk};
use std::fmt::{self, Write as _};

/// Some of a table's entries (`Doc::sels`, `Doc::args`, ...), or a piece of the text: from `start`
/// up to `end`. What a node doesn't have is an empty range at the place it would be: ask
/// `is_empty`, never compare the numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Range {
    pub start: u32,
    pub end: u32,
}

impl Range {
    pub fn new(start: u32, end: u32) -> Self {
        Range { start, end }
    }
    /// Nothing, at `at`
    pub fn empty(at: u32) -> Self {
        Range::new(at, at)
    }
    pub fn is_empty(self) -> bool {
        self.start == self.end
    }
    pub fn len(self) -> usize {
        (self.end - self.start) as usize
    }
    /// To index the table or the text with
    pub fn indexes(self) -> std::ops::Range<usize> {
        self.start as usize..self.end as usize
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value<'a> {
    Var(&'a str),
    Int(i64),
    Float(f64),
    /// raw token, quotes and escapes included
    Str(&'a str),
    Bool(bool),
    Null,
    Enum(&'a str),
    List(Vec<Value<'a>>),
    Object(Vec<(&'a str, Value<'a>)>),
}

/// A type reference, names borrowed from the text it was read from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ty<'a> {
    Named(&'a str),
    List(Box<Ty<'a>>),
    NonNull(Box<Ty<'a>>),
}

impl<'a> Ty<'a> {
    pub fn inner(&self) -> &'a str {
        match self {
            Ty::Named(n) => n,
            Ty::List(t) | Ty::NonNull(t) => t.inner(),
        }
    }
    pub fn is_non_null(&self) -> bool {
        matches!(self, Ty::NonNull(_))
    }
    pub fn is_list(&self) -> bool {
        matches!(self, Ty::List(_))
    }
    /// the type without its outer `!`s
    pub fn unwrap_non_null(&self) -> &Ty<'a> {
        match self {
            Ty::NonNull(t) => t.unwrap_non_null(),
            _ => self,
        }
    }
    /// How many lists wrap the named type, `[[Product!]]!` is 2.
    pub fn list_depth(&self) -> usize {
        match self {
            Ty::List(t) => 1 + t.list_depth(),
            Ty::NonNull(t) => t.list_depth(),
            Ty::Named(_) => 0,
        }
    }
    /// what's inside a list or non-null, a named type is its own
    pub fn of(&self) -> &Ty<'a> {
        match self {
            Ty::List(t) | Ty::NonNull(t) => t,
            Ty::Named(_) => self,
        }
    }
}

impl fmt::Display for Ty<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Ty::Named(n) => f.write_str(n),
            Ty::List(t) => write!(f, "[{t}]"),
            Ty::NonNull(t) => write!(f, "{t}!"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpKind {
    Shorthand,
    Query,
    Mutation,
    Subscription,
}

#[derive(Clone, Copy, Debug)]
pub enum Def {
    Op(u32),
    Frag(u32),
}

#[derive(Clone, Copy, Debug)]
pub enum Sel {
    Field(u32),
    Inline(u32),
    Spread(u32),
}

#[derive(Clone, Debug)]
pub struct Op<'a> {
    pub kind: OpKind,
    /// the `query` / `mutation` / `subscription` keyword
    pub pos: u32,
    pub name: Option<&'a str>,
    pub vars: Range,
    pub dirs: Range,
    pub set: Range,
}

#[derive(Clone, Debug)]
pub struct Frag<'a> {
    pub pos: u32,
    pub name: &'a str,
    pub cond: &'a str,
    pub dirs: Range,
    pub set: Range,
}

#[derive(Clone, Debug)]
pub struct Field<'a> {
    pub pos: u32,
    pub alias: Option<&'a str>,
    pub name: &'a str,
    pub args: Range,
    pub dirs: Range,
    pub set: Range,
    /// the text of `(...)`, empty without arguments
    pub args_span: Range,
    /// the text of the directives, empty without them
    pub dirs_span: Range,
}

#[derive(Clone, Debug)]
pub struct Inline<'a> {
    /// the token right after `...`
    pub pos: u32,
    pub cond: Option<&'a str>,
    pub dirs: Range,
    pub set: Range,
    pub dirs_span: Range,
}

#[derive(Clone, Debug)]
pub struct Spread<'a> {
    /// the fragment name
    pub pos: u32,
    pub name: &'a str,
    pub dirs: Range,
    pub dirs_span: Range,
}

#[derive(Clone, Debug)]
pub struct Dir<'a> {
    /// the `@`
    pub pos: u32,
    pub name: &'a str,
    pub args: Range,
}

#[derive(Clone, Debug)]
pub struct Arg<'a> {
    pub name: &'a str,
    pub value: Value<'a>,
}

#[derive(Clone, Debug)]
pub struct VarDef<'a> {
    /// the `$`, or the description string in front of it
    pub pos: u32,
    pub name: &'a str,
    pub ty: Ty<'a>,
    pub default: Option<Value<'a>>,
    /// the text from the `$` to the end of the default value
    pub span: Range,
}

#[derive(Default)]
pub struct Doc<'a> {
    pub src: &'a str,
    pub defs: Vec<Def>,
    pub ops: Vec<Op<'a>>,
    pub frags: Vec<Frag<'a>>,
    pub sels: Vec<Sel>,
    pub fields: Vec<Field<'a>>,
    pub inlines: Vec<Inline<'a>>,
    pub spreads: Vec<Spread<'a>>,
    pub dirs: Vec<Dir<'a>>,
    pub args: Vec<Arg<'a>>,
    pub vars: Vec<VarDef<'a>>,
    /// Strings with escapes or in block quotes, decoded once, by where their token starts
    decoded: Vec<(u32, Box<str>)>,
}

impl<'a> Doc<'a> {
    /// A string value's text (`Value::Str` keeps the raw token): quotes taken off, escapes
    /// decoded. Only strings that need decoding were copied, the rest are slices of the text.
    pub fn string<'d>(&'d self, raw: &'d str) -> &'d str {
        let at = (raw.as_ptr() as usize).wrapping_sub(self.src.as_ptr() as usize);
        if let Ok(i) = self
            .decoded
            .binary_search_by_key(&at, |(at, _)| *at as usize)
        {
            return &self.decoded[i].1;
        }
        match crate::unquote(raw) {
            std::borrow::Cow::Borrowed(text) => text,
            std::borrow::Cow::Owned(_) => {
                debug_assert!(false, "a string value from another document: {raw}");
                ""
            }
        }
    }

    /// The operation `name` picks (the first one called that), or without a name the only one
    /// there is: `None` when there are none or several
    pub fn operation(&self, name: Option<&str>) -> Option<&Op<'a>> {
        match (name, self.ops.as_slice()) {
            (Some(name), ops) => ops.iter().find(|op| op.name == Some(name)),
            (None, [op]) => Some(op),
            (None, _) => None,
        }
    }

    pub fn set(&self, r: Range) -> &[Sel] {
        &self.sels[r.indexes()]
    }
    pub fn dirs(&self, r: Range) -> &[Dir<'a>] {
        &self.dirs[r.indexes()]
    }
    pub fn args(&self, r: Range) -> &[Arg<'a>] {
        &self.args[r.indexes()]
    }
    pub fn vars(&self, r: Range) -> &[VarDef<'a>] {
        &self.vars[r.indexes()]
    }
    pub fn sel_dirs(&self, s: Sel) -> &[Dir<'a>] {
        match s {
            Sel::Field(i) => self.dirs(self.fields[i as usize].dirs),
            Sel::Inline(i) => self.dirs(self.inlines[i as usize].dirs),
            Sel::Spread(i) => self.dirs(self.spreads[i as usize].dirs),
        }
    }
}

/// A parsed document that owns its text, so it can travel from the parse stage to validation and
/// the planner, which then don't parse the text again
pub struct Parsed {
    // Declared before `src`, so it's dropped first: it borrows from `src`.
    doc: Doc<'static>,
    src: std::sync::Arc<str>,
}

impl Parsed {
    pub fn new(src: std::sync::Arc<str>) -> Result<Parsed, ParseError> {
        Self::with_limit(src, u32::MAX)
    }

    /// `new`, reading at most `max_tokens` tokens
    pub fn with_limit(src: std::sync::Arc<str>, max_tokens: u32) -> Result<Parsed, ParseError> {
        // SAFETY: the document points only into `src`'s heap bytes, which never move and live as
        // long as `self`. `doc()` hands it out with `self`'s lifetime, never `'static`
        let text: &'static str = unsafe { &*(src.as_ref() as *const str) };
        Ok(Parsed {
            doc: parse_with_limit(text, max_tokens)?,
            src,
        })
    }

    pub fn doc(&self) -> &Doc<'_> {
        &self.doc
    }

    pub fn text(&self) -> &str {
        &self.src
    }
}

impl std::fmt::Debug for Parsed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Parsed").field(&self.src).finish()
    }
}

// graphql-tools stops at 50 brackets open at once. A schema counts only the brackets of types
// and values, the ones that nest: type bodies and argument lists never do.
pub(crate) const MAX_DEPTH: u32 = 50;
// the router's own printed requests inline fragments, so they nest deeper than the client's
// text did (validation lets that reach 256 with fragments counted); still stack-safe
const MAX_PRINTED_DEPTH: u32 = 512;

struct Parser<'a> {
    lexer: Lex<'a>,
    values: ValueReader,
    doc: Doc<'a>,
    stack: Vec<Sel>,
}

/// The grammar operations and schemas share: values, type references and strings, and the
/// limit on brackets open at once
pub(crate) struct ValueReader {
    depth: u32,
    max_depth: u32,
    /// Strings with escapes or in block quotes, decoded once, by the offset their token starts
    /// at in the text
    pub decoded: Vec<(u32, Box<str>)>,
}

/// Why a text doesn't parse, and where: the token it stopped at, line and column from 1,
/// counted like the validation errors' locations (a tab is 8 columns, a BOM and `\r` none)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub line: u32,
    pub column: u32,
    pub message: String,
    /// It has more tokens than `limits.max_tokens` allows
    pub token_limit: bool,
}

impl ParseError {
    #[cold]
    fn at(src: &str, at: usize, message: String, token_limit: bool) -> Self {
        let (line, column) = crate::validation::fmt::positions(src, &[at as u32])[0];
        ParseError {
            line: line as u32,
            column: column as u32,
            message,
            token_limit,
        }
    }
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Parse error at {}:{}: {}",
            self.line, self.column, self.message
        )
    }
}

impl std::error::Error for ParseError {}

pub fn parse(src: &str) -> Result<Doc<'_>, ParseError> {
    parse_with_limit(src, u32::MAX)
}

/// `parse` for text the router printed itself, like a subgraph request. Never for client input.
pub fn parse_printed(src: &str) -> Result<Doc<'_>, ParseError> {
    parse_inner(src, u32::MAX, MAX_PRINTED_DEPTH)
}

/// `parse`, turning down a text with more than `max_tokens` tokens (every token counts once)
pub fn parse_with_limit(src: &str, max_tokens: u32) -> Result<Doc<'_>, ParseError> {
    parse_inner(src, max_tokens, MAX_DEPTH)
}

fn parse_inner(src: &str, max_tokens: u32, max_depth: u32) -> Result<Doc<'_>, ParseError> {
    let mut p = Parser {
        lexer: Lex::with_limit(src, max_tokens),
        values: ValueReader::new(max_depth),
        doc: Doc {
            src,
            ..Doc::default()
        },
        stack: Vec::new(),
    };
    let done = p.document();
    p.doc.decoded = p.values.decoded;
    // past the limit the rest reads as the end of the text, so it may even look complete
    if p.lexer.over_limit {
        let message = "token limit exceeded".to_string();
        return Err(ParseError::at(src, p.lexer.start, message, true));
    }
    match done {
        Ok(()) => Ok(p.doc),
        Err(message) => Err(ParseError::at(src, p.lexer.start, message, false)),
    }
}

impl<'a> Parser<'a> {
    fn document(&mut self) -> Result<(), String> {
        if self.lexer.tk == Tk::Eof {
            return Err(self.lexer.err("expected an operation or a fragment"));
        }
        while self.lexer.tk != Tk::Eof {
            self.definition()?;
        }
        Ok(())
    }

    fn at(&self) -> u32 {
        self.lexer.start as u32
    }

    fn open(&mut self, c: u8) -> Result<(), String> {
        self.values.open(&mut self.lexer, c)
    }

    fn close(&mut self, c: u8) -> Result<(), String> {
        self.values.close(&mut self.lexer, c)
    }

    fn definition(&mut self) -> Result<(), String> {
        if self.lexer.tk == Tk::Punct(b'{') {
            let pos = self.at();
            let set = self.selection_set()?;
            let vars = Range::empty(self.doc.vars.len() as u32);
            let dirs = Range::empty(self.doc.dirs.len() as u32);
            self.push_op(OpKind::Shorthand, pos, None, vars, dirs, set);
            return Ok(());
        }
        let kind = match self.lexer.text() {
            _ if self.lexer.tk != Tk::Name => return Err(self.lexer.err("expected a definition")),
            "query" => OpKind::Query,
            "mutation" => OpKind::Mutation,
            "subscription" => OpKind::Subscription,
            "fragment" => return self.fragment(),
            _ => return Err(self.lexer.err("expected a definition")),
        };
        let pos = self.at();
        self.lexer.bump();
        let name = if self.lexer.tk == Tk::Name {
            Some(self.lexer.name()?)
        } else {
            None
        };
        let vars = self.var_defs()?;
        let dirs = self.directives()?;
        let set = self.selection_set()?;
        self.push_op(kind, pos, name, vars, dirs, set);
        Ok(())
    }

    fn push_op(
        &mut self,
        kind: OpKind,
        pos: u32,
        name: Option<&'a str>,
        vars: Range,
        dirs: Range,
        set: Range,
    ) {
        self.doc.defs.push(Def::Op(self.doc.ops.len() as u32));
        self.doc.ops.push(Op {
            kind,
            pos,
            name,
            vars,
            dirs,
            set,
        });
    }

    fn fragment(&mut self) -> Result<(), String> {
        let pos = self.at();
        self.lexer.bump();
        let name = self.lexer.name()?;
        if !self.lexer.is("on") {
            return Err(self.lexer.err("expected 'on'"));
        }
        self.lexer.bump();
        let cond = self.lexer.name()?;
        let dirs = self.directives()?;
        let set = self.selection_set()?;
        self.doc.defs.push(Def::Frag(self.doc.frags.len() as u32));
        self.doc.frags.push(Frag {
            pos,
            name,
            cond,
            dirs,
            set,
        });
        Ok(())
    }

    fn var_defs(&mut self) -> Result<Range, String> {
        let start = self.doc.vars.len() as u32;
        if self.lexer.tk != Tk::Punct(b'(') {
            return Ok(Range::empty(start));
        }
        self.open(b'(')?;
        loop {
            let pos = self.at();
            // a description means nothing to validation
            if self.lexer.tk == Tk::Str {
                self.values.description(&mut self.lexer)?;
            }
            let dollar = self.at();
            self.lexer.expect(b'$')?;
            let name = self.lexer.name()?;
            self.lexer.expect(b':')?;
            let ty = self.values.ty(&mut self.lexer)?;
            let default = if self.lexer.tk == Tk::Punct(b'=') {
                self.lexer.bump();
                Some(self.values.value(&mut self.lexer, true)?)
            } else {
                None
            };
            self.doc.vars.push(VarDef {
                pos,
                name,
                ty,
                default,
                span: Range::new(dollar, self.lexer.prev_end() as u32),
            });
            if self.lexer.tk == Tk::Punct(b')') {
                break;
            }
        }
        self.close(b')')?;
        Ok(Range::new(start, self.doc.vars.len() as u32))
    }

    fn directives(&mut self) -> Result<Range, String> {
        Ok(self.directives_spanned()?.0)
    }

    /// The directives and their text
    fn directives_spanned(&mut self) -> Result<(Range, Range), String> {
        let start = self.doc.dirs.len() as u32;
        let text_start = self.at();
        while self.lexer.tk == Tk::Punct(b'@') {
            let pos = self.at();
            self.lexer.bump();
            let name = self.lexer.name()?;
            let args = self.arguments()?;
            self.doc.dirs.push(Dir { pos, name, args });
        }
        let end = self.doc.dirs.len() as u32;
        let text_end = if end == start {
            text_start
        } else {
            self.lexer.prev_end() as u32
        };
        Ok((Range::new(start, end), Range::new(text_start, text_end)))
    }

    fn arguments(&mut self) -> Result<Range, String> {
        let start = self.doc.args.len() as u32;
        if self.lexer.tk != Tk::Punct(b'(') {
            return Ok(Range::empty(start));
        }
        self.open(b'(')?;
        loop {
            let name = self.lexer.name()?;
            self.lexer.expect(b':')?;
            let value = self.values.value(&mut self.lexer, false)?;
            self.doc.args.push(Arg { name, value });
            if self.lexer.tk == Tk::Punct(b')') {
                break;
            }
        }
        self.close(b')')?;
        Ok(Range::new(start, self.doc.args.len() as u32))
    }

    fn selection_set(&mut self) -> Result<Range, String> {
        self.open(b'{')?;
        let mark = self.stack.len();
        loop {
            self.selection()?;
            if self.lexer.tk == Tk::Punct(b'}') {
                break;
            }
        }
        self.close(b'}')?;
        let start = self.doc.sels.len() as u32;
        self.doc.sels.extend(self.stack.drain(mark..));
        Ok(Range::new(start, self.doc.sels.len() as u32))
    }

    fn selection(&mut self) -> Result<(), String> {
        if self.lexer.tk == Tk::Name {
            return self.field();
        }
        if self.lexer.tk != Tk::Spread {
            return Err(self.lexer.err("expected a selection"));
        }
        self.lexer.bump();
        let pos = self.at();
        let cond = if self.lexer.is("on") {
            self.lexer.bump();
            Some(self.lexer.name()?)
        } else {
            None
        };
        if cond.is_none() && self.lexer.tk == Tk::Name {
            let name = self.lexer.name()?;
            let (dirs, dirs_span) = self.directives_spanned()?;
            self.stack.push(Sel::Spread(self.doc.spreads.len() as u32));
            self.doc.spreads.push(Spread {
                pos,
                name,
                dirs,
                dirs_span,
            });
            return Ok(());
        }
        let (dirs, dirs_span) = self.directives_spanned()?;
        let set = self.selection_set()?;
        self.stack.push(Sel::Inline(self.doc.inlines.len() as u32));
        self.doc.inlines.push(Inline {
            pos,
            cond,
            dirs,
            set,
            dirs_span,
        });
        Ok(())
    }

    fn field(&mut self) -> Result<(), String> {
        let pos = self.at();
        let first = self.lexer.name()?;
        let (alias, name) = if self.lexer.tk == Tk::Punct(b':') {
            self.lexer.bump();
            (Some(first), self.lexer.name()?)
        } else {
            (None, first)
        };
        let args_start = self.at();
        let args = self.arguments()?;
        let args_span = if args.is_empty() {
            Range::empty(args_start)
        } else {
            Range::new(args_start, self.lexer.prev_end() as u32)
        };
        let (dirs, dirs_span) = self.directives_spanned()?;
        let set = if self.lexer.tk == Tk::Punct(b'{') {
            self.selection_set()?
        } else {
            Range::empty(self.doc.sels.len() as u32)
        };
        self.stack.push(Sel::Field(self.doc.fields.len() as u32));
        self.doc.fields.push(Field {
            pos,
            alias,
            name,
            args,
            dirs,
            set,
            args_span,
            dirs_span,
        });
        Ok(())
    }
}

impl ValueReader {
    pub fn new(max_depth: u32) -> Self {
        ValueReader {
            depth: 0,
            max_depth,
            decoded: Vec::new(),
        }
    }

    #[inline]
    pub fn open(&mut self, lexer: &mut Lex<'_>, c: u8) -> Result<(), String> {
        lexer.expect(c)?;
        self.depth += 1;
        if self.depth > self.max_depth {
            return Err("recursion limit exceeded".into());
        }
        Ok(())
    }

    #[inline]
    pub fn close(&mut self, lexer: &mut Lex<'_>, c: u8) -> Result<(), String> {
        lexer.expect(c)?;
        self.depth -= 1;
        Ok(())
    }

    /// A string nothing reads back, checked like any other
    #[inline]
    pub fn description<'a>(&mut self, lexer: &mut Lex<'a>) -> Result<&'a str, String> {
        let raw = &lexer.src[lexer.start..lexer.end];
        crate::check_string(raw).map_err(|e| lexer.err(e))?;
        lexer.bump();
        Ok(raw)
    }

    /// A string value: its raw token, and its text in `decoded` when that isn't a slice of it
    #[inline]
    fn string<'a>(&mut self, lexer: &mut Lex<'a>) -> Result<&'a str, String> {
        let raw = &lexer.src[lexer.start..lexer.end];
        let text = crate::decode(raw).map_err(|e| lexer.err(e))?;
        if let std::borrow::Cow::Owned(text) = text {
            self.decoded
                .push((lexer.start as u32, text.into_boxed_str()));
        }
        lexer.bump();
        Ok(raw)
    }

    #[inline]
    pub fn ty<'a>(&mut self, lexer: &mut Lex<'a>) -> Result<Ty<'a>, String> {
        let t = if lexer.tk == Tk::Punct(b'[') {
            self.open(lexer, b'[')?;
            let t = self.ty(lexer)?;
            self.close(lexer, b']')?;
            Ty::List(Box::new(t))
        } else {
            Ty::Named(lexer.name()?)
        };
        if lexer.tk != Tk::Punct(b'!') {
            return Ok(t);
        }
        lexer.bump();
        Ok(Ty::NonNull(Box::new(t)))
    }

    /// A value, without variables when `const_only`
    #[inline]
    pub fn value<'a>(
        &mut self,
        lexer: &mut Lex<'a>,
        const_only: bool,
    ) -> Result<Value<'a>, String> {
        match lexer.tk {
            Tk::Name => {
                let v = match lexer.text() {
                    "true" => Value::Bool(true),
                    "false" => Value::Bool(false),
                    "null" => Value::Null,
                    t => Value::Enum(t),
                };
                lexer.bump();
                Ok(v)
            }
            Tk::Num => {
                let v = number(lexer.text()).ok_or_else(|| lexer.err("bad number"))?;
                lexer.bump();
                Ok(v)
            }
            Tk::Str => Ok(Value::Str(self.string(lexer)?)),
            Tk::Punct(b'$') if !const_only => {
                lexer.bump();
                Ok(Value::Var(lexer.name()?))
            }
            Tk::Punct(b'[') => {
                self.open(lexer, b'[')?;
                let mut items = Vec::new();
                while lexer.tk != Tk::Punct(b']') {
                    if lexer.tk == Tk::Eof {
                        return Err(lexer.err("expected ']'"));
                    }
                    items.push(self.value(lexer, const_only)?);
                }
                self.close(lexer, b']')?;
                Ok(Value::List(items))
            }
            Tk::Punct(b'{') => {
                self.open(lexer, b'{')?;
                let mut fields = Vec::new();
                while lexer.tk != Tk::Punct(b'}') {
                    let name = lexer.name()?;
                    lexer.expect(b':')?;
                    fields.push((name, self.value(lexer, const_only)?));
                }
                self.close(lexer, b'}')?;
                Ok(Value::Object(fields))
            }
            _ => Err(lexer.err("expected a value")),
        }
    }
}

// graphql-tools number checks, same acceptance
pub(crate) fn number(t: &str) -> Option<Value<'_>> {
    let real = t.find('.');
    let exp = t.find(['e', 'E']);
    if real.is_none() && exp.is_none() {
        if !check_int(t) {
            return None;
        }
        return t.parse().ok().map(Value::Int);
    }
    if !check_float(t, exp, real) {
        return None;
    }
    t.parse().ok().map(Value::Float)
}

fn check_int(v: &str) -> bool {
    v == "0"
        || v == "-0"
        || (!v.starts_with('0')
            && v != "-"
            && !v.starts_with("-0")
            && v[1..].bytes().all(|x| x.is_ascii_digit()))
}

fn check_dec(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|x| x.is_ascii_digit())
}

fn check_exp(v: &str) -> bool {
    check_dec(v.strip_prefix(['-', '+']).unwrap_or(v))
}

fn check_float(v: &str, exp: Option<usize>, real: Option<usize>) -> bool {
    match (exp, real) {
        (Some(e), Some(r)) if e < r => false,
        (Some(e), Some(r)) => {
            check_int(&v[..r]) && check_dec(&v[r + 1..e]) && check_exp(&v[e + 1..])
        }
        (Some(e), None) => check_int(&v[..e]) && check_exp(&v[e + 1..]),
        (None, Some(r)) => check_int(&v[..r]) && check_dec(&v[r + 1..]),
        (None, None) => false,
    }
}

/// Operations and fragments, two spaces of indentation, a blank line between definitions.
/// Strings print as their raw tokens
pub fn print(document: &Doc<'_>) -> String {
    let mut out = String::new();
    for (i, def) in document.defs.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        match *def {
            Def::Op(i) => {
                let op = &document.ops[i as usize];
                let keyword = match op.kind {
                    OpKind::Shorthand => "",
                    OpKind::Query => "query",
                    OpKind::Mutation => "mutation",
                    OpKind::Subscription => "subscription",
                };
                out.push_str(keyword);
                if let Some(name) = op.name {
                    let _ = write!(out, " {name}");
                }
                print_list(&mut out, document.vars(op.vars), |out, var| {
                    let _ = write!(out, "${}: {}", var.name, var.ty);
                    if let Some(default) = &var.default {
                        let _ = write!(out, " = {default}");
                    }
                });
                print_directives(&mut out, document, op.dirs);
                if !keyword.is_empty() {
                    out.push(' ');
                }
                print_set(&mut out, document, op.set, 0);
            }
            Def::Frag(i) => {
                let fragment = &document.frags[i as usize];
                let _ = write!(out, "fragment {} on {}", fragment.name, fragment.cond);
                print_directives(&mut out, document, fragment.dirs);
                out.push(' ');
                print_set(&mut out, document, fragment.set, 0);
            }
        }
        out.push('\n');
    }
    out
}

fn print_set(out: &mut String, document: &Doc<'_>, set: Range, depth: usize) {
    out.push_str("{\n");
    let indent = "  ".repeat(depth + 1);
    for sel in document.set(set) {
        out.push_str(&indent);
        match *sel {
            Sel::Field(i) => {
                let field = &document.fields[i as usize];
                if let Some(alias) = field.alias {
                    let _ = write!(out, "{alias}: ");
                }
                out.push_str(field.name);
                print_arguments(out, document.args(field.args));
                print_directives(out, document, field.dirs);
                if !field.set.is_empty() {
                    out.push(' ');
                    print_set(out, document, field.set, depth + 1);
                }
            }
            Sel::Spread(i) => {
                let spread = &document.spreads[i as usize];
                let _ = write!(out, "...{}", spread.name);
                print_directives(out, document, spread.dirs);
            }
            Sel::Inline(i) => {
                let inline = &document.inlines[i as usize];
                out.push_str("...");
                if let Some(cond) = inline.cond {
                    let _ = write!(out, " on {cond}");
                }
                print_directives(out, document, inline.dirs);
                out.push(' ');
                print_set(out, document, inline.set, depth + 1);
            }
        }
        out.push('\n');
    }
    out.push_str(&"  ".repeat(depth));
    out.push('}');
}

fn print_directives(out: &mut String, document: &Doc<'_>, dirs: Range) {
    for dir in document.dirs(dirs) {
        let _ = write!(out, " @{}", dir.name);
        print_arguments(out, document.args(dir.args));
    }
}

fn print_arguments(out: &mut String, args: &[Arg<'_>]) {
    print_list(out, args, |out, arg| {
        let _ = write!(out, "{}: {}", arg.name, arg.value);
    });
}

/// `(a, b)`, nothing for no items
fn print_list<T>(out: &mut String, items: &[T], mut item: impl FnMut(&mut String, &T)) {
    for (i, x) in items.iter().enumerate() {
        out.push_str(if i == 0 { "(" } else { ", " });
        item(out, x);
    }
    if !items.is_empty() {
        out.push(')');
    }
}

#[cfg(test)]
mod tests {
    use super::{parse, parse_printed, parse_with_limit, ParseError};

    fn limited(text: &str, max: u32) -> ParseError {
        parse_with_limit(text, max).err().expect("an error")
    }

    fn error(text: &str) -> String {
        parse(text).err().map(|e| e.to_string()).unwrap_or_default()
    }

    /// Without a name only a lone operation is picked; a name picks the first one called that
    #[test]
    fn picks_operations_strictly() {
        fn name<'t>(text: &'t str, wanted: Option<&str>) -> Option<Option<&'t str>> {
            parse(text).unwrap().operation(wanted).map(|op| op.name)
        }
        assert_eq!(name("{ a }", None), Some(None));
        assert_eq!(name("fragment F on Q { a }", None), None);
        assert_eq!(name("query A { a } query B { b }", None), None);
        assert_eq!(
            name("query A { a } query B { b }", Some("B")),
            Some(Some("B"))
        );
        assert_eq!(name("query A { a }", Some("C")), None);
    }

    /// Columns count like the validation errors' locations: a tab is 8, a BOM and `\r` none
    #[test]
    fn columns_count_tabs_like_validation() {
        let at = |text: &str| {
            let e = limited(text, 1);
            (e.line, e.column)
        };
        assert_eq!(at("{\tme { id } }"), (1, 10));
        assert_eq!(at("{\n\t\tme"), (2, 17));
        assert_eq!(at("\u{feff}{ me"), (1, 3));
        assert_eq!(at("{\r\nme"), (2, 1));
    }

    /// Every exponent digit, signed or not; an exponent needs one
    #[test]
    fn float_exponents() {
        for d in 0..=9 {
            for e in [
                format!("1e{d}"),
                format!("1.0E{d}"),
                format!("1e+{d}"),
                format!("1e-{d}"),
                format!("1e0{d}"),
            ] {
                assert!(parse(&format!("{{f(x:{e})}}")).is_ok(), "{e}");
            }
        }
        for bad in ["1e", "1e+", "1e-", "1.0e", "1ex", "1e1x"] {
            assert!(parse(&format!("{{f(x:{bad})}}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn errors_say_where_and_what_was_found() {
        assert_eq!(
            error("{ i bad query"),
            "Parse error at 1:14: expected a selection, found the end of the document"
        );
        assert_eq!(
            error(""),
            "Parse error at 1:1: expected an operation or a fragment, found the end of the document"
        );
        assert_eq!(
            error("{ a\n  b(\n }"),
            "Parse error at 3:2: expected a name, found `}`"
        );
        assert_eq!(
            error("query Q($a)"),
            "Parse error at 1:11: expected ':', found `)`"
        );
    }

    /// A character no token starts with is shown whole, and columns count characters
    #[test]
    fn non_ascii_outside_strings() {
        assert_eq!(
            error("{ été }"),
            "Parse error at 1:3: expected a selection, found `é`"
        );
        assert_eq!(
            error("é"),
            "Parse error at 1:1: expected a definition, found `é`"
        );
        assert_eq!(
            error("{ a(x: \"é) }"),
            "Parse error at 1:8: unterminated string value, found a string"
        );
        assert!(parse("{ a(x: \"\"\"é").is_err());
        assert!(parse("{ a(x: \"é\") }").is_ok());
    }

    /// A name can't start right after a number; a string or a BOM can
    #[test]
    fn what_may_follow_a_number() {
        assert!(parse("{ a(x: [123on, 4]) }").is_err());
        assert!(parse("{ a(x: 5true) }").is_err());
        assert!(parse("{ a(x: [1\"s\", 2]) }").is_ok());
        assert!(parse("{ a(x: [1\u{feff}, 2]) }").is_ok());
    }

    /// The router's own printed text may nest deeper than a client's
    #[test]
    fn printed_text_nests_deeper() {
        let deep = format!("{}a{}", "{ a ".repeat(100), " }".repeat(100));
        assert!(parse(&deep).is_err());
        assert!(parse_printed(&deep).is_ok());
        let too_deep = format!("{}a{}", "{ a ".repeat(600), " }".repeat(600));
        assert!(parse_printed(&too_deep).is_err());
    }

    /// Every token counts once, strings and numbers too, and the error points at the first
    /// token over the limit
    #[test]
    fn token_limit() {
        let text = "query {\n  me {\n    id\n  }\n}";
        // query { me { id } }: 7 tokens
        assert!(parse_with_limit(text, 7).is_ok());
        let over = limited(text, 4);
        assert!(over.token_limit);
        assert_eq!((over.line, over.column), (3, 5));
        // the limit hit right before the last token still turns it down
        assert!(limited(text, 6).token_limit);

        let values = r#"{ a(s: "x", f: 1.5, b: """y""") }"#;
        // { a ( s : "x" f : 1.5 b : """y""" ) }: 14
        assert!(parse_with_limit(values, 14).is_ok());
        assert!(limited(values, 13).token_limit);
        // a plain parse error stays one when it's within the limit
        assert!(!limited("{ a(", 100).token_limit);
    }
}
