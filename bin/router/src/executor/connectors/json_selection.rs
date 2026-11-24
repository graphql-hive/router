//! Hive Router’s own implementation of a `@connect` / `selection` mapping language.
//!
//! Apollo describes the full **JSONSelection** grammar in their router repository (see
//! `apollo-federation/src/connectors/json_selection`). This file does **not** depend on, link
//! against, or copy any Apollo crate. Instead, it provides a small hand-written parser plus
//! evaluator that recognizes a useful subset:
//!
//! ```text
//! Selection := NamedField*
//! NamedField := (Alias ":")? Path SubBlock?
//! Alias := Ident
//! Path  := Head Step* (`---` Path)? (`|` Path)*
//! Head  := `$status` | `$args` | `$this` | `$batch` | `$` | `@` | `$(` Lit `)` | Ident | LitNumber | LitString
//! Step  := `.` Ident | `[` Int `]` | `?` | `->` Ident MethodArgs?
//! MethodArgs := `(` LitExpr (`,` LitExpr)* `)`
//! Lit   := Number | String | Bool | Null | Array | Object | Path
//! Array := `[` (Lit (`,` Lit)*)? `]`
//! Object := `{` (Ident `:` Lit)* `}`
//! SubBlock := `{` NamedField* `}`
//! ```
//!
//! Built-in methods (lower-camelCase, applied on the current value via `->name(args)`):
//! see [`apply_method`] for the full list. The grammar additionally supports the spread
//! operator `... path` inside a sub-selection (Apollo Connectors `connect/v0.4` preview), which
//! evaluates `path` and merges the resulting object's keys into the surrounding selection.
//! Combined with `->match(…)` returning per-case object literals that include a `__typename`
//! string, this enables abstract-type (interface / union) resolution from a single connector.

use regex_automata::meta::Regex;
use sonic_rs::{json, Array as SonicArray, JsonContainerTrait, JsonValueTrait, Object as SonicObject, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct Selection {
    pub fields: Vec<NamedField>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NamedField {
    pub alias: String,
    pub path: Path,
    pub sub: Option<Selection>,
    /// Apollo Connectors `connect/v0.4` preview: when `true` the path's evaluated object is
    /// merged into the surrounding selection result rather than written under `alias`. Used by
    /// abstract-type resolution (`... type->match([…])`).
    pub spread: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Path {
    pub head: Head,
    pub steps: Vec<Step>,
    pub coalesce: Vec<Path>,
    pub default: Option<Box<Path>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Head {
    Status,
    ArgsRoot,
    ThisRoot,
    BatchRoot,
    /// Apollo's `$response` variable (currently exposes `$response.headers`).
    ResponseRoot,
    Root,
    At,
    Lit(Lit),
    Key(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Field(String),
    Index(i64),
    Optional,
    Method(String, Vec<Lit>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Lit {
    Null,
    Bool(bool),
    Number(f64),
    Str(String),
    Array(Vec<Lit>),
    Object(Vec<(String, Lit)>),
    Path(Box<Path>),
}

#[derive(Debug, Clone, Copy)]
pub struct EvalCtx<'a> {
    pub args: &'a Value,
    pub this: Option<&'a Value>,
    pub batch: Option<&'a Value>,
    pub status: u16,
    /// The original value passed to [`apply_selection_to`]; `$` resolves to it (Apollo treats
    /// `$` as the selection root). `@` always refers to the current value being evaluated.
    pub selection_root: Option<&'a Value>,
    /// Apollo Connectors v0.4 preview: while a `->match(…)` arm's `then` literal is being
    /// evaluated, `@` is bound to the value the method was matched on (e.g. the discriminator
    /// field). When `None`, `@` falls back to the current evaluation value.
    pub at: Option<&'a Value>,
    /// Apollo's `$response` variable. The value is expected to expose `headers` as an object
    /// whose keys are header names and whose values are arrays of strings (one entry per
    /// occurrence). Used by `errors.message` / `errors.extensions` mappings.
    pub response: Option<&'a Value>,
}

#[derive(Debug)]
pub struct ParseError(pub String);

pub fn strip_hash_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_str: Option<char> = None;
    for line in input.lines() {
        let mut buf = String::with_capacity(line.len());
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if let Some(q) = in_str {
                buf.push(c);
                if c == '\\' {
                    if let Some(&n) = chars.peek() {
                        buf.push(n);
                        chars.next();
                    }
                } else if c == q {
                    in_str = None;
                }
            } else if c == '"' || c == '\'' {
                in_str = Some(c);
                buf.push(c);
            } else if c == '#' {
                break;
            } else {
                buf.push(c);
            }
        }
        out.push_str(buf.trim_end_matches('\r'));
        out.push('\n');
    }
    out
}

struct Lexer<'a> {
    src: &'a [u8],
    pos: usize,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src: src.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn peek_n(&self, n: usize) -> Option<u8> {
        self.src.get(self.pos + n).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn starts_with(&self, s: &str) -> bool {
        self.src
            .get(self.pos..self.pos + s.len())
            .is_some_and(|sl| sl == s.as_bytes())
    }

    fn rest(&self) -> &str {
        std::str::from_utf8(&self.src[self.pos..]).unwrap_or("")
    }

    fn at_eof(&self) -> bool {
        self.pos >= self.src.len()
    }
}

fn is_ident_start(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphabetic()
}

fn is_ident_cont(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphanumeric()
}

fn parse_ident(lx: &mut Lexer<'_>) -> Option<String> {
    lx.skip_ws();
    let start = lx.pos;
    let b = lx.peek()?;
    if !is_ident_start(b) {
        return None;
    }
    lx.pos += 1;
    while lx.pos < lx.src.len() && is_ident_cont(lx.src[lx.pos]) {
        lx.pos += 1;
    }
    Some(std::str::from_utf8(&lx.src[start..lx.pos]).ok()?.to_string())
}

fn parse_string_lit(lx: &mut Lexer<'_>) -> Result<String, ParseError> {
    let q = lx
        .bump()
        .ok_or_else(|| ParseError("expected string literal".into()))?;
    if q != b'\'' && q != b'"' {
        return Err(ParseError(format!(
            "expected '\\'' or '\"' for string literal, got {:?}",
            q as char
        )));
    }
    let mut out = String::new();
    while let Some(b) = lx.bump() {
        match b {
            b'\\' => {
                let n = lx
                    .bump()
                    .ok_or_else(|| ParseError("unterminated string escape".into()))?;
                match n {
                    b'n' => out.push('\n'),
                    b't' => out.push('\t'),
                    b'r' => out.push('\r'),
                    b'\\' => out.push('\\'),
                    b'\'' => out.push('\''),
                    b'"' => out.push('"'),
                    other => out.push(other as char),
                }
            }
            x if x == q => return Ok(out),
            other => out.push(other as char),
        }
    }
    Err(ParseError("unterminated string literal".into()))
}

fn parse_number_lit(lx: &mut Lexer<'_>) -> Result<f64, ParseError> {
    lx.skip_ws();
    let start = lx.pos;
    if lx.peek() == Some(b'-') {
        lx.pos += 1;
    }
    while lx.pos < lx.src.len() && lx.src[lx.pos].is_ascii_digit() {
        lx.pos += 1;
    }
    if lx.peek() == Some(b'.') {
        lx.pos += 1;
        while lx.pos < lx.src.len() && lx.src[lx.pos].is_ascii_digit() {
            lx.pos += 1;
        }
    }
    let s = std::str::from_utf8(&lx.src[start..lx.pos])
        .map_err(|e| ParseError(format!("number parse: {e}")))?;
    s.parse::<f64>()
        .map_err(|e| ParseError(format!("number parse '{s}': {e}")))
}

fn parse_array_inner(lx: &mut Lexer<'_>) -> Result<Lit, ParseError> {
    lx.pos += 1;
    let mut out = Vec::new();
    lx.skip_ws();
    if lx.peek() == Some(b']') {
        lx.pos += 1;
        return Ok(Lit::Array(out));
    }
    loop {
        let l = parse_lit(lx)?;
        out.push(l);
        lx.skip_ws();
        match lx.peek() {
            Some(b',') => {
                lx.pos += 1;
            }
            Some(b']') => {
                lx.pos += 1;
                return Ok(Lit::Array(out));
            }
            Some(other) => {
                return Err(ParseError(format!(
                    "expected ',' or ']' in array literal, got {:?}",
                    other as char
                )))
            }
            None => return Err(ParseError("unterminated array literal".into())),
        }
    }
}

fn parse_object_inner(lx: &mut Lexer<'_>) -> Result<Lit, ParseError> {
    lx.pos += 1;
    let mut out = Vec::new();
    lx.skip_ws();
    if lx.peek() == Some(b'}') {
        lx.pos += 1;
        return Ok(Lit::Object(out));
    }
    loop {
        lx.skip_ws();
        let key = if matches!(lx.peek(), Some(b'\'') | Some(b'"')) {
            parse_string_lit(lx)?
        } else {
            parse_ident(lx).ok_or_else(|| {
                ParseError("expected identifier or string as object key".into())
            })?
        };
        lx.skip_ws();
        let v = if lx.peek() == Some(b':') {
            lx.pos += 1;
            parse_lit(lx)?
        } else {
            // Apollo connect/v0.4 shorthand: `{ author }` desugars to `{ author: author }` so
            // `->match` arms can mention discriminator-derived field names without repetition.
            Lit::Path(Box::new(Path {
                head: Head::Key(key.clone()),
                steps: Vec::new(),
                coalesce: Vec::new(),
                default: None,
            }))
        };
        out.push((key, v));
        lx.skip_ws();
        match lx.peek() {
            Some(b',') => {
                lx.pos += 1;
            }
            Some(b'}') => {
                lx.pos += 1;
                return Ok(Lit::Object(out));
            }
            Some(other) => {
                return Err(ParseError(format!(
                    "expected ',' or '}}' in object literal, got {:?}",
                    other as char
                )))
            }
            None => return Err(ParseError("unterminated object literal".into())),
        }
    }
}

/// Parse the trailing path steps (`.field`, `[i]`, `?`, `->method(...)`) on a literal head, so
/// expressions like `["bad: ", resultType]->joinNotNull(' ')` and `{ a: 1 }.a` work inside
/// method args / match arms.
fn maybe_chain_steps_on_lit(lx: &mut Lexer<'_>, head_lit: Lit) -> Result<Lit, ParseError> {
    lx.skip_ws();
    let has_step = lx.starts_with("->")
        || lx.peek() == Some(b'.')
        || lx.peek() == Some(b'[')
        || (lx.peek() == Some(b'?')
            && matches!(lx.peek_n(1), Some(b'.') | Some(b'[') | Some(b'-')));
    if !has_step {
        return Ok(head_lit);
    }
    let mut steps = Vec::new();
    loop {
        lx.skip_ws();
        if lx.starts_with("->") {
            lx.pos += 2;
            let name = parse_ident(lx)
                .ok_or_else(|| ParseError("expected method name after '->'".into()))?;
            let args = parse_method_args(lx, &name)?;
            steps.push(Step::Method(name, args));
            continue;
        }
        if lx.peek() == Some(b'?') {
            let next = lx.peek_n(1);
            if !matches!(next, Some(b'.') | Some(b'[') | Some(b'-')) {
                lx.pos += 1;
                steps.push(Step::Optional);
                continue;
            }
        }
        if lx.peek() == Some(b'.') {
            if lx.peek_n(1) == Some(b'.') {
                break;
            }
            lx.pos += 1;
            if matches!(lx.peek(), Some(b'\'') | Some(b'"')) {
                let name = parse_string_lit(lx)?;
                steps.push(Step::Field(name));
                continue;
            }
            let name = parse_ident(lx)
                .ok_or_else(|| ParseError("expected identifier after '.'".into()))?;
            steps.push(Step::Field(name));
            continue;
        }
        if lx.peek() == Some(b'[') {
            lx.pos += 1;
            lx.skip_ws();
            let n = parse_number_lit(lx)? as i64;
            lx.skip_ws();
            if lx.peek() != Some(b']') {
                return Err(ParseError("expected ']' after array index".into()));
            }
            lx.pos += 1;
            steps.push(Step::Index(n));
            continue;
        }
        break;
    }
    Ok(Lit::Path(Box::new(Path {
        head: Head::Lit(head_lit),
        steps,
        coalesce: Vec::new(),
        default: None,
    })))
}

fn parse_lit(lx: &mut Lexer<'_>) -> Result<Lit, ParseError> {
    lx.skip_ws();
    match lx.peek() {
        Some(b'\'') | Some(b'"') => {
            let s = parse_string_lit(lx)?;
            maybe_chain_steps_on_lit(lx, Lit::Str(s))
        }
        Some(b'[') => {
            let arr = parse_array_inner(lx)?;
            maybe_chain_steps_on_lit(lx, arr)
        }
        Some(b'{') => {
            let obj = parse_object_inner(lx)?;
            maybe_chain_steps_on_lit(lx, obj)
        }
        Some(b'-') | Some(b'0'..=b'9') => {
            let n = parse_number_lit(lx)?;
            maybe_chain_steps_on_lit(lx, Lit::Number(n))
        }
        Some(_) => {
            if lx.starts_with("true") {
                lx.pos += 4;
                maybe_chain_steps_on_lit(lx, Lit::Bool(true))
            } else if lx.starts_with("false") {
                lx.pos += 5;
                maybe_chain_steps_on_lit(lx, Lit::Bool(false))
            } else if lx.starts_with("null") {
                lx.pos += 4;
                maybe_chain_steps_on_lit(lx, Lit::Null)
            } else {
                let p = parse_path(lx)?;
                Ok(Lit::Path(Box::new(p)))
            }
        }
        None => Err(ParseError("expected literal".into())),
    }
}

fn parse_method_args(lx: &mut Lexer<'_>, method: &str) -> Result<Vec<Lit>, ParseError> {
    lx.skip_ws();
    if lx.peek() != Some(b'(') {
        return Ok(Vec::new());
    }
    lx.pos += 1;
    let mut out = Vec::new();
    lx.skip_ws();
    if lx.peek() == Some(b')') {
        lx.pos += 1;
        return Ok(out);
    }
    let is_match = method == "match";
    loop {
        let first = parse_lit(lx)?;
        lx.skip_ws();
        let lit = if is_match && lx.peek() == Some(b':') {
            lx.pos += 1;
            let then_lit = parse_lit(lx)?;
            Lit::Array(vec![first, then_lit])
        } else {
            first
        };
        out.push(lit);
        lx.skip_ws();
        match lx.peek() {
            Some(b',') => {
                lx.pos += 1;
            }
            Some(b')') => {
                lx.pos += 1;
                return Ok(out);
            }
            Some(other) => {
                return Err(ParseError(format!(
                    "expected ',' or ')' in method args, got {:?}",
                    other as char
                )))
            }
            None => return Err(ParseError("unterminated method args".into())),
        }
    }
}

fn parse_head(lx: &mut Lexer<'_>) -> Result<Head, ParseError> {
    lx.skip_ws();
    if lx.starts_with("$status") {
        lx.pos += "$status".len();
        return Ok(Head::Status);
    }
    if lx.starts_with("$args") {
        lx.pos += "$args".len();
        return Ok(Head::ArgsRoot);
    }
    if lx.starts_with("$this") {
        lx.pos += "$this".len();
        return Ok(Head::ThisRoot);
    }
    if lx.starts_with("$batch") {
        lx.pos += "$batch".len();
        return Ok(Head::BatchRoot);
    }
    if lx.starts_with("$response") {
        lx.pos += "$response".len();
        return Ok(Head::ResponseRoot);
    }
    if lx.starts_with("$(") {
        lx.pos += 2;
        let l = parse_lit(lx)?;
        lx.skip_ws();
        if lx.peek() != Some(b')') {
            return Err(ParseError("expected ')' after $(...) literal".into()));
        }
        lx.pos += 1;
        return Ok(Head::Lit(l));
    }
    if lx.peek() == Some(b'$') {
        lx.pos += 1;
        return Ok(Head::Root);
    }
    if lx.peek() == Some(b'@') {
        lx.pos += 1;
        return Ok(Head::At);
    }
    match lx.peek() {
        Some(b'\'') | Some(b'"') => Ok(Head::Lit(Lit::Str(parse_string_lit(lx)?))),
        Some(b'-') | Some(b'0'..=b'9') => Ok(Head::Lit(Lit::Number(parse_number_lit(lx)?))),
        Some(b'[') | Some(b'{') => Ok(Head::Lit(parse_lit(lx)?)),
        _ => {
            let id = parse_ident(lx)
                .ok_or_else(|| ParseError(format!("unexpected token at '{}'", lx.rest())))?;
            Ok(Head::Key(id))
        }
    }
}

fn parse_path(lx: &mut Lexer<'_>) -> Result<Path, ParseError> {
    let head = parse_head(lx)?;
    let mut steps = Vec::new();
    loop {
        lx.skip_ws();
        if lx.starts_with("->") {
            lx.pos += 2;
            let name = parse_ident(lx)
                .ok_or_else(|| ParseError("expected method name after '->'".into()))?;
            let args = parse_method_args(lx, &name)?;
            steps.push(Step::Method(name, args));
            continue;
        }
        if lx.peek() == Some(b'?') {
            let next = lx.peek_n(1);
            if !matches!(next, Some(b'.') | Some(b'[') | Some(b'-')) {
                lx.pos += 1;
                steps.push(Step::Optional);
                continue;
            }
        }
        if lx.peek() == Some(b'.') {
            // Stop short of the `...` spread token so the outer selection parser can pick it up.
            if lx.peek_n(1) == Some(b'.') {
                break;
            }
            lx.pos += 1;
            // Apollo permits quoting a field name to allow non-identifier characters such as
            // dashes (`$response.headers.'x-my-header'`).
            if matches!(lx.peek(), Some(b'\'') | Some(b'"')) {
                let name = parse_string_lit(lx)?;
                steps.push(Step::Field(name));
                continue;
            }
            let name = parse_ident(lx)
                .ok_or_else(|| ParseError("expected identifier after '.'".into()))?;
            steps.push(Step::Field(name));
            continue;
        }
        if lx.starts_with(" > ") || lx.starts_with(">") {
            if lx.starts_with(" > ") {
                lx.pos += 3;
            } else if lx.peek() == Some(b'>') && !lx.starts_with("->") {
                let prev = lx.src.get(lx.pos.saturating_sub(1)).copied();
                if matches!(prev, Some(b' ')) || lx.pos == 0 {
                    lx.pos += 1;
                } else {
                    break;
                }
            }
            let name = parse_ident(lx).ok_or_else(|| {
                ParseError("expected identifier after path separator '>'".into())
            })?;
            steps.push(Step::Field(name));
            continue;
        }
        if lx.peek() == Some(b'[') {
            lx.pos += 1;
            lx.skip_ws();
            let n = parse_number_lit(lx)? as i64;
            lx.skip_ws();
            if lx.peek() != Some(b']') {
                return Err(ParseError("expected ']' after array index".into()));
            }
            lx.pos += 1;
            steps.push(Step::Index(n));
            continue;
        }
        break;
    }
    let mut coalesce = Vec::new();
    let mut default: Option<Box<Path>> = None;
    loop {
        lx.skip_ws();
        if lx.starts_with("|") && !lx.starts_with("||") {
            lx.pos += 1;
            let alt = parse_path_alt(lx)?;
            coalesce.push(alt);
            continue;
        }
        if lx.starts_with("---") {
            lx.pos += 3;
            let d = parse_path_alt(lx)?;
            default = Some(Box::new(d));
            break;
        }
        break;
    }
    Ok(Path {
        head,
        steps,
        coalesce,
        default,
    })
}

fn parse_path_alt(lx: &mut Lexer<'_>) -> Result<Path, ParseError> {
    let head = parse_head(lx)?;
    let mut steps = Vec::new();
    loop {
        lx.skip_ws();
        if lx.starts_with("->") {
            lx.pos += 2;
            let name = parse_ident(lx)
                .ok_or_else(|| ParseError("expected method name after '->'".into()))?;
            let args = parse_method_args(lx, &name)?;
            steps.push(Step::Method(name, args));
            continue;
        }
        if lx.peek() == Some(b'.') {
            if lx.peek_n(1) == Some(b'.') {
                break;
            }
            lx.pos += 1;
            if matches!(lx.peek(), Some(b'\'') | Some(b'"')) {
                let name = parse_string_lit(lx)?;
                steps.push(Step::Field(name));
                continue;
            }
            let name = parse_ident(lx)
                .ok_or_else(|| ParseError("expected identifier after '.'".into()))?;
            steps.push(Step::Field(name));
            continue;
        }
        if lx.peek() == Some(b'[') {
            lx.pos += 1;
            let n = parse_number_lit(lx)? as i64;
            lx.skip_ws();
            if lx.peek() != Some(b']') {
                return Err(ParseError("expected ']' after array index".into()));
            }
            lx.pos += 1;
            steps.push(Step::Index(n));
            continue;
        }
        break;
    }
    Ok(Path {
        head,
        steps,
        coalesce: Vec::new(),
        default: None,
    })
}

fn parse_named_field(lx: &mut Lexer<'_>) -> Result<Option<NamedField>, ParseError> {
    lx.skip_ws();
    if lx.at_eof() || lx.peek() == Some(b'}') {
        return Ok(None);
    }
    // Apollo Connectors v0.4 spread: `... path` evaluates `path` and merges the resulting
    // object's keys into the surrounding selection.
    if lx.starts_with("...") {
        lx.pos += 3;
        let path = parse_path(lx)?;
        lx.skip_ws();
        return Ok(Some(NamedField {
            alias: String::new(),
            path,
            sub: None,
            spread: true,
        }));
    }
    let saved = lx.pos;
    let alias_opt = parse_ident(lx);
    lx.skip_ws();
    let (alias, path): (String, Path) = match (&alias_opt, lx.peek()) {
        (Some(a), Some(b':')) => {
            lx.pos += 1;
            let p = parse_path(lx)?;
            (a.clone(), p)
        }
        _ => {
            lx.pos = saved;
            let p = parse_path(lx)?;
            let alias = match (&p.head, p.steps.last()) {
                (Head::Key(k), None) => k.clone(),
                (_, Some(Step::Field(name))) => name.clone(),
                (Head::Key(k), Some(_)) => k.clone(),
                _ => return Err(ParseError(format!(
                    "selection path requires an alias (no obvious GraphQL field name): '{}'",
                    lx.rest()
                ))),
            };
            (alias, p)
        }
    };
    lx.skip_ws();
    let sub = if lx.peek() == Some(b'{') {
        lx.pos += 1;
        let mut fields = Vec::new();
        while let Some(f) = parse_named_field(lx)? {
            fields.push(f);
        }
        lx.skip_ws();
        if lx.peek() != Some(b'}') {
            return Err(ParseError("expected '}' to close sub-selection".into()));
        }
        lx.pos += 1;
        Some(Selection { fields })
    } else {
        None
    };
    Ok(Some(NamedField {
        alias,
        path,
        sub,
        spread: false,
    }))
}

pub fn parse_selection(input: &str) -> Result<Selection, ParseError> {
    let cleaned = strip_hash_comments(input);
    let mut lx = Lexer::new(&cleaned);
    let mut fields = Vec::new();
    while let Some(f) = parse_named_field(&mut lx)? {
        fields.push(f);
    }
    lx.skip_ws();
    if !lx.at_eof() {
        return Err(ParseError(format!(
            "unexpected trailing input in selection: '{}'",
            lx.rest()
        )));
    }
    Ok(Selection { fields })
}

/// Parse the entire input as a single [`Path`] (used for scalar root selection like `$(true)`,
/// `$status`, `$status->match(…)`, `$.foo.bar`).
pub fn parse_single_path(input: &str) -> Result<Path, ParseError> {
    let cleaned = strip_hash_comments(input);
    let mut lx = Lexer::new(&cleaned);
    let p = parse_path(&mut lx)?;
    lx.skip_ws();
    if !lx.at_eof() {
        return Err(ParseError(format!(
            "trailing input after path: '{}'",
            lx.rest()
        )));
    }
    Ok(p)
}

fn lit_to_value(l: &Lit, current: Option<&Value>, ctx: &EvalCtx) -> Option<Value> {
    Some(match l {
        Lit::Null => json!(null),
        Lit::Bool(b) => json!(*b),
        Lit::Number(n) => {
            if n.fract() == 0.0 && n.is_finite() {
                json!(*n as i64)
            } else {
                json!(*n)
            }
        }
        Lit::Str(s) => json!(s.clone()),
        Lit::Array(items) => {
            let mut arr: Vec<Value> = Vec::with_capacity(items.len());
            for it in items {
                arr.push(lit_to_value(it, current, ctx)?);
            }
            Value::from(arr)
        }
        Lit::Object(pairs) => {
            let mut obj = SonicObject::new();
            for (k, v) in pairs {
                obj.insert(k.as_str(), lit_to_value(v, current, ctx)?);
            }
            Value::from(obj)
        }
        Lit::Path(p) => eval_path(current, p.as_ref(), ctx)?,
    })
}

fn step_index(arr: &SonicArray, idx: i64) -> Option<&Value> {
    let len = arr.len() as i64;
    let real = if idx < 0 { len + idx } else { idx };
    if real < 0 || real >= len {
        return None;
    }
    arr.iter().nth(real as usize)
}

fn step_field(v: &Value, name: &str) -> Option<Value> {
    if let Some(arr) = v.as_array() {
        let mut out = Vec::with_capacity(arr.len());
        for el in arr.iter() {
            let got = step_field(el, name).unwrap_or_else(|| json!(null));
            out.push(got);
        }
        return Some(Value::from(out));
    }
    v.get(name).map(|x| x.clone())
}

fn apply_step(current: &Value, step: &Step, ctx: &EvalCtx) -> Option<Value> {
    match step {
        Step::Field(name) => step_field(current, name),
        Step::Index(i) => current.as_array().and_then(|a| step_index(a, *i)).cloned(),
        Step::Optional => Some(current.clone()),
        Step::Method(name, args) => apply_method(current, name, args, ctx),
    }
}

fn eval_head(head: &Head, current: Option<&Value>, ctx: &EvalCtx) -> Option<Value> {
    match head {
        Head::Status => Some(json!(ctx.status as i64)),
        Head::ArgsRoot => Some(ctx.args.clone()),
        Head::ThisRoot => ctx.this.cloned(),
        Head::BatchRoot => ctx.batch.cloned(),
        Head::ResponseRoot => ctx.response.cloned(),
        Head::Root => ctx.selection_root.cloned().or_else(|| current.cloned()),
        Head::At => ctx.at.cloned().or_else(|| current.cloned()),
        Head::Lit(l) => lit_to_value(l, current, ctx),
        Head::Key(k) => {
            let cur = current?;
            step_field(cur, k)
        }
    }
}

pub fn eval_path(current: Option<&Value>, path: &Path, ctx: &EvalCtx) -> Option<Value> {
    if let Some(v) = eval_path_one(current, &PathRef(&path.head, &path.steps), ctx) {
        if !v.is_null() {
            return Some(v);
        }
    }
    for alt in &path.coalesce {
        if let Some(v) = eval_path_one(current, &PathRef(&alt.head, &alt.steps), ctx) {
            if !v.is_null() {
                return Some(v);
            }
        }
    }
    if let Some(d) = path.default.as_ref() {
        if let Some(v) = eval_path_one(current, &PathRef(&d.head, &d.steps), ctx) {
            return Some(v);
        }
    }
    None
}

struct PathRef<'a>(&'a Head, &'a [Step]);

fn eval_path_one(current: Option<&Value>, p: &PathRef<'_>, ctx: &EvalCtx) -> Option<Value> {
    let head_val = eval_head(p.0, current, ctx)?;
    let mut cur: Value = head_val;
    let mut steps = p.1.iter().peekable();
    while let Some(step) = steps.next() {
        let optional_next = matches!(steps.peek(), Some(Step::Optional));
        match apply_step(&cur, step, ctx) {
            Some(next) => cur = next,
            None => {
                if optional_next {
                    cur = json!(null);
                    steps.next();
                } else {
                    return None;
                }
            }
        }
    }
    Some(cur)
}

fn apply_method(current: &Value, name: &str, args: &[Lit], ctx: &EvalCtx) -> Option<Value> {
    let resolved_args: Vec<Value> = args
        .iter()
        .filter_map(|l| lit_to_value(l, Some(current), ctx))
        .collect();
    match name {
        "first" => current.as_array().and_then(|a| a.iter().next().cloned()),
        "last" => current.as_array().and_then(|a| a.iter().last().cloned()),
        "size" => {
            if let Some(a) = current.as_array() {
                Some(json!(a.len() as i64))
            } else if let Some(s) = current.as_str() {
                Some(json!(s.chars().count() as i64))
            } else {
                current.as_object().map(|o| json!(o.iter().count() as i64))
            }
        }
        "slice" => {
            let start = resolved_args
                .first()
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let end = resolved_args.get(1).and_then(|v| v.as_i64());
            if let Some(arr) = current.as_array() {
                let len = arr.len() as i64;
                let s = clamp_index(start, len) as usize;
                let e = end
                    .map(|e| clamp_index(e, len))
                    .unwrap_or(len) as usize;
                let mut out = Vec::new();
                for (i, el) in arr.iter().enumerate() {
                    if i >= s && i < e {
                        out.push(el.clone());
                    }
                }
                Some(Value::from(out))
            } else if let Some(s) = current.as_str() {
                let chars: Vec<char> = s.chars().collect();
                let len = chars.len() as i64;
                let s_i = clamp_index(start, len) as usize;
                let e_i = end.map(|e| clamp_index(e, len)).unwrap_or(len) as usize;
                Some(json!(chars[s_i..e_i].iter().collect::<String>()))
            } else {
                None
            }
        }
        "joinNotNull" => {
            let sep = resolved_args
                .first()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| ",".to_string());
            let arr = current.as_array()?;
            let mut parts: Vec<String> = Vec::with_capacity(arr.len());
            for el in arr.iter() {
                if el.is_null() {
                    continue;
                }
                parts.push(value_to_plain_string(el));
            }
            Some(json!(parts.join(&sep)))
        }
        "keys" => current.as_object().map(|o| {
            let v: Vec<Value> = o
                .iter()
                .map(|(k, _)| json!(object_key_str(k).to_string()))
                .collect();
            Value::from(v)
        }),
        "values" => current.as_object().map(|o| {
            let v: Vec<Value> = o.iter().map(|(_, v)| v.clone()).collect();
            Value::from(v)
        }),
        "entries" => current.as_object().map(|o| {
            let v: Vec<Value> = o
                .iter()
                .map(|(k, val)| {
                    let mut e = SonicObject::new();
                    e.insert("key", json!(object_key_str(k).to_string()));
                    e.insert("value", val.clone());
                    Value::from(e)
                })
                .collect();
            Value::from(v)
        }),
        "match" => apply_match(current, args, ctx),
        "echo" => resolved_args.into_iter().next().or(Some(current.clone())),
        "default" => {
            if current.is_null() {
                resolved_args.into_iter().next().or(Some(json!(null)))
            } else {
                Some(current.clone())
            }
        }
        "eq" => {
            let other = resolved_args.first()?;
            Some(json!(value_eq(current, other)))
        }
        "not" => Some(json!(!truthy(current))),
        "and" => {
            let other = resolved_args.first()?;
            Some(json!(truthy(current) && truthy(other)))
        }
        "or" => {
            let other = resolved_args.first()?;
            Some(json!(truthy(current) || truthy(other)))
        }
        "gt" | "gte" | "lt" | "lte" => apply_compare(current, resolved_args.first()?, name),
        "add" | "sub" | "mul" | "div" | "mod" => apply_arith(current, resolved_args.first()?, name),
        "min" | "max" => apply_min_max(current, name),
        "length" => match current {
            v if v.is_null() => Some(json!(0i64)),
            v if v.as_array().is_some() => v.as_array().map(|a| json!(a.len() as i64)),
            v if v.as_str().is_some() => v.as_str().map(|s| json!(s.chars().count() as i64)),
            v if v.as_object().is_some() => v.as_object().map(|o| json!(o.iter().count() as i64)),
            _ => Some(json!(0i64)),
        },
        "parseInt" => current
            .as_str()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .map(|n| json!(n))
            .or_else(|| current.as_i64().map(|n| json!(n))),
        "parseFloat" => current
            .as_str()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .map(|n| json!(n))
            .or_else(|| current.as_f64().map(|n| json!(n))),
        "toString" => Some(json!(value_to_plain_string(current))),
        "toLowerCase" => current.as_str().map(|s| json!(s.to_lowercase())),
        "toUpperCase" => current.as_str().map(|s| json!(s.to_uppercase())),
        "trim" => current.as_str().map(|s| json!(s.trim().to_string())),
        "concat" => {
            let other = resolved_args.first()?;
            if let (Some(a), Some(b)) = (current.as_array(), other.as_array()) {
                let mut out: Vec<Value> = a.iter().cloned().collect();
                for el in b.iter() {
                    out.push(el.clone());
                }
                return Some(Value::from(out));
            }
            let mut s = value_to_plain_string(current);
            s.push_str(&value_to_plain_string(other));
            Some(json!(s))
        }
        "hasKey" => {
            let key = resolved_args.first().and_then(|v| v.as_str().map(str::to_string))?;
            Some(json!(current.get(&key).is_some()))
        }
        "filter" => apply_filter(current, args, ctx),
        "find" => apply_find(current, args, ctx),
        "map" => apply_map(current, args, ctx),
        "contains" => {
            let arr = current.as_array()?;
            let needle = resolved_args.first()?;
            Some(json!(arr.iter().any(|el| value_eq(el, needle))))
        }
        "in" => {
            let any_match = resolved_args.iter().any(|a| value_eq(current, a));
            Some(json!(any_match))
        }
        "ne" => {
            let other = resolved_args.first()?;
            Some(json!(!value_eq(current, other)))
        }
        "get" => apply_get(current, resolved_args.first()?),
        "jsonStringify" => {
            let s = sonic_rs::to_string(current).ok()?;
            Some(json!(s))
        }
        "count" => current.as_array().map(|a| json!(a.len() as i64)),
        "sum" => apply_sum(current),
        "avg" => apply_avg(current),
        "parseBool" => parse_bool_value(current),
        "matches" => {
            let s = current.as_str()?;
            let pattern = resolved_args.first().and_then(|v| v.as_str())?;
            let re = Regex::new(pattern).ok()?;
            Some(json!(re.is_match(s.as_bytes())))
        }
        "replace" => {
            let s = current.as_str()?;
            let needle = resolved_args.first().and_then(|v| v.as_str())?;
            let repl = resolved_args
                .get(1)
                .and_then(|v| v.as_str())
                .unwrap_or("");
            Some(json!(s.replace(needle, repl)))
        }
        "split" => {
            let s = current.as_str()?;
            let sep = resolved_args.first().and_then(|v| v.as_str()).unwrap_or("");
            let parts: Vec<Value> = if sep.is_empty() {
                s.chars().map(|c| json!(c.to_string())).collect()
            } else {
                s.split(sep).map(|p| json!(p.to_string())).collect()
            };
            Some(Value::from(parts))
        }
        _ => None,
    }
}

fn apply_sum(current: &Value) -> Option<Value> {
    let arr = current.as_array()?;
    let mut int_sum: i128 = 0;
    let mut all_int = true;
    let mut float_sum: f64 = 0.0;
    for el in arr.iter() {
        if el.is_null() {
            continue;
        }
        if let Some(n) = el.as_i64() {
            int_sum += n as i128;
            float_sum += n as f64;
            continue;
        }
        if let Some(n) = el.as_f64() {
            all_int = false;
            float_sum += n;
            continue;
        }
        return None;
    }
    if all_int && (i64::MIN as i128..=i64::MAX as i128).contains(&int_sum) {
        Some(json!(int_sum as i64))
    } else {
        Some(json!(float_sum))
    }
}

fn apply_avg(current: &Value) -> Option<Value> {
    let arr = current.as_array()?;
    let mut count: usize = 0;
    let mut sum: f64 = 0.0;
    for el in arr.iter() {
        if el.is_null() {
            continue;
        }
        if let Some(n) = el.as_f64() {
            sum += n;
            count += 1;
        } else {
            return None;
        }
    }
    if count == 0 {
        return None;
    }
    Some(json!(sum / count as f64))
}

fn parse_bool_value(current: &Value) -> Option<Value> {
    if let Some(b) = current.as_bool() {
        return Some(json!(b));
    }
    if let Some(n) = current.as_i64() {
        return Some(json!(n != 0));
    }
    if let Some(s) = current.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" | "on" => Some(json!(true)),
            "false" | "no" | "0" | "off" | "" => Some(json!(false)),
            _ => None,
        };
    }
    None
}

fn apply_compare(current: &Value, other: &Value, op: &str) -> Option<Value> {
    let ord = compare_values(current, other)?;
    let result = match op {
        "gt" => ord == std::cmp::Ordering::Greater,
        "gte" => ord != std::cmp::Ordering::Less,
        "lt" => ord == std::cmp::Ordering::Less,
        "lte" => ord != std::cmp::Ordering::Greater,
        _ => return None,
    };
    Some(json!(result))
}

fn compare_values(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
        return Some(x.cmp(&y));
    }
    if let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) {
        return x.partial_cmp(&y);
    }
    if let (Some(x), Some(y)) = (a.as_str(), b.as_str()) {
        return Some(x.cmp(y));
    }
    None
}

fn apply_arith(current: &Value, other: &Value, op: &str) -> Option<Value> {
    if let (Some(x), Some(y)) = (current.as_i64(), other.as_i64()) {
        let r = match op {
            "add" => x.checked_add(y),
            "sub" => x.checked_sub(y),
            "mul" => x.checked_mul(y),
            "div" if y != 0 => x.checked_div(y),
            "mod" if y != 0 => x.checked_rem(y),
            _ => None,
        };
        return r.map(|n| json!(n));
    }
    let x = current.as_f64()?;
    let y = other.as_f64()?;
    let r = match op {
        "add" => x + y,
        "sub" => x - y,
        "mul" => x * y,
        "div" if y != 0.0 => x / y,
        "mod" if y != 0.0 => x % y,
        _ => return None,
    };
    Some(json!(r))
}

fn apply_min_max(current: &Value, op: &str) -> Option<Value> {
    let arr = current.as_array()?;
    let mut best: Option<Value> = None;
    for el in arr.iter() {
        if el.is_null() {
            continue;
        }
        match best {
            None => best = Some(el.clone()),
            Some(ref b) => {
                let take = match (op, compare_values(el, b)) {
                    ("min", Some(std::cmp::Ordering::Less)) => true,
                    ("max", Some(std::cmp::Ordering::Greater)) => true,
                    _ => false,
                };
                if take {
                    best = Some(el.clone());
                }
            }
        }
    }
    best
}

fn apply_filter(current: &Value, args: &[Lit], ctx: &EvalCtx) -> Option<Value> {
    let pred = args.first()?;
    let arr = current.as_array()?;
    let mut out = Vec::new();
    for el in arr.iter() {
        let scoped = scoped_ctx(ctx, el);
        let matched = match pred {
            Lit::Path(p) => eval_path(Some(el), p.as_ref(), &scoped)
                .map(|v| truthy(&v))
                .unwrap_or(false),
            other => lit_to_value(other, Some(el), &scoped)
                .map(|v| truthy(&v))
                .unwrap_or(false),
        };
        if matched {
            out.push(el.clone());
        }
    }
    Some(Value::from(out))
}

fn apply_map(current: &Value, args: &[Lit], ctx: &EvalCtx) -> Option<Value> {
    let mapper = args.first()?;
    let arr = current.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for el in arr.iter() {
        let scoped = scoped_ctx(ctx, el);
        let v = match mapper {
            Lit::Path(p) => eval_path(Some(el), p.as_ref(), &scoped)?,
            other => lit_to_value(other, Some(el), &scoped)?,
        };
        out.push(v);
    }
    Some(Value::from(out))
}

/// Apollo's array `->find(predicate)` returns the first element that matches the predicate
/// (a literal evaluated with `@` bound to the element).
fn apply_find(current: &Value, args: &[Lit], ctx: &EvalCtx) -> Option<Value> {
    let pred = args.first()?;
    let arr = current.as_array()?;
    for el in arr.iter() {
        let scoped = scoped_ctx(ctx, el);
        let matched = match pred {
            Lit::Path(p) => eval_path(Some(el), p.as_ref(), &scoped)
                .map(|v| truthy(&v))
                .unwrap_or(false),
            other => lit_to_value(other, Some(el), &scoped)
                .map(|v| truthy(&v))
                .unwrap_or(false),
        };
        if matched {
            return Some(el.clone());
        }
    }
    None
}

/// Apollo's `->get(key)`: numeric key indexes strings (chars) and arrays, string keys access
/// object properties.
fn apply_get(current: &Value, key: &Value) -> Option<Value> {
    if let Some(idx) = key.as_i64() {
        if let Some(arr) = current.as_array() {
            let len = arr.len() as i64;
            let i = if idx < 0 { len + idx } else { idx };
            if i < 0 || i >= len {
                return None;
            }
            return arr.iter().nth(i as usize).cloned();
        }
        if let Some(s) = current.as_str() {
            let chars: Vec<char> = s.chars().collect();
            let len = chars.len() as i64;
            let i = if idx < 0 { len + idx } else { idx };
            if i < 0 || i >= len {
                return None;
            }
            return Some(json!(chars[i as usize].to_string()));
        }
        return None;
    }
    if let Some(name) = key.as_str() {
        if let Some(obj) = current.as_object() {
            for (k, v) in obj.iter() {
                if object_key_str(k) == name {
                    return Some(v.clone());
                }
            }
            return None;
        }
    }
    None
}

/// Inside `->map(…)` / `->filter(…)` the current array element becomes the new selection root,
/// so `$.field` references the element rather than the original upstream JSON.
fn scoped_ctx<'a>(parent: &EvalCtx<'a>, current: &'a Value) -> EvalCtx<'a> {
    EvalCtx {
        selection_root: Some(current),
        at: None,
        ..*parent
    }
}

fn object_key_str<T: AsRef<str> + ?Sized>(k: &T) -> &str {
    k.as_ref()
}

fn clamp_index(i: i64, len: i64) -> i64 {
    if i < 0 {
        (len + i).max(0)
    } else {
        i.min(len).max(0)
    }
}

fn truthy(v: &Value) -> bool {
    if v.is_null() {
        return false;
    }
    if let Some(b) = v.as_bool() {
        return b;
    }
    if let Some(n) = v.as_i64() {
        return n != 0;
    }
    if let Some(s) = v.as_str() {
        return !s.is_empty();
    }
    if let Some(a) = v.as_array() {
        return a.len() > 0;
    }
    if let Some(o) = v.as_object() {
        return o.iter().count() > 0;
    }
    true
}

fn value_eq(a: &Value, b: &Value) -> bool {
    if a.is_null() && b.is_null() {
        return true;
    }
    if let (Some(x), Some(y)) = (a.as_bool(), b.as_bool()) {
        return x == y;
    }
    if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
        return x == y;
    }
    if let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) {
        return x == y;
    }
    if let (Some(x), Some(y)) = (a.as_str(), b.as_str()) {
        return x == y;
    }
    sonic_rs::to_string(a)
        .ok()
        .zip(sonic_rs::to_string(b).ok())
        .is_some_and(|(x, y)| x == y)
}

fn value_to_plain_string(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(n) = v.as_i64() {
        return n.to_string();
    }
    if let Some(n) = v.as_u64() {
        return n.to_string();
    }
    if let Some(n) = v.as_f64() {
        return n.to_string();
    }
    if let Some(b) = v.as_bool() {
        return b.to_string();
    }
    sonic_rs::to_string(v).unwrap_or_default()
}

fn apply_match(current: &Value, args: &[Lit], ctx: &EvalCtx) -> Option<Value> {
    // Apollo's `->match` semantics:
    //   * `case` is compared to the value the method was matched on (`current` here).
    //   * `then` is evaluated against the *outer* selection root so bare `field` references in
    //     the then-object resolve against the parent record, matching the v0.4 preview docs.
    //   * `@` inside both case and then resolves to the matched-on value.
    let mut default_branch: Option<&Lit> = None;
    let then_root_value: Value;
    let then_root: Option<&Value> = match ctx.selection_root {
        Some(r) => Some(r),
        None => {
            then_root_value = current.clone();
            Some(&then_root_value)
        }
    };
    let then_ctx = EvalCtx {
        at: Some(current),
        ..*ctx
    };
    for arm in args {
        let Lit::Array(items) = arm else {
            continue;
        };
        if items.len() != 2 {
            continue;
        }
        let case_lit = &items[0];
        let then_lit = &items[1];
        let is_default_arm = match case_lit {
            Lit::Path(p) => matches!(&p.head, Head::Key(k) if k == "_") && p.steps.is_empty(),
            Lit::Str(s) => s == "_",
            _ => false,
        };
        if is_default_arm {
            default_branch = Some(then_lit);
            continue;
        }
        // `@` inside the case expression resolves to the matched-on value as well, so a
        // catch-all `[@, …]` case (Apollo's union example) always matches.
        let case_ctx = EvalCtx {
            at: Some(current),
            ..*ctx
        };
        let cv = lit_to_value(case_lit, Some(current), &case_ctx)?;
        if value_eq(current, &cv) {
            return lit_to_value(then_lit, then_root, &then_ctx);
        }
    }
    default_branch.and_then(|l| lit_to_value(l, then_root, &then_ctx))
}

/// Apollo's JSONSelection allows a top-level **PathSelection** of the form `$.path { sub }` (or
/// any of the variable heads `$args`, `$this`, `$batch`, `$status`, `@`). Unlike a NamedSelection
/// (multiple field-aliased entries that wrap into an object), a PathSelection's result *is* the
/// value at `path` (optionally re-mapped through `sub`) — there is no implicit wrapper. This is
/// what allows `selection: "$.results { id title }"` to expose the upstream `results` array as
/// the connector's root response.
pub fn apply_path_selection(
    root: &Value,
    path: &Path,
    sub: Option<&Selection>,
    ctx: &EvalCtx,
) -> Result<Value, String> {
    let inner_ctx = EvalCtx {
        selection_root: Some(root),
        at: None,
        ..*ctx
    };
    let v = match eval_path(Some(root), path, &inner_ctx) {
        Some(v) => v,
        None => return Ok(json!(null)),
    };
    match sub {
        Some(s) => map_with_sub(&v, s, &inner_ctx),
        None => Ok(v),
    }
}

pub fn apply_selection_to(root: &Value, sel: &Selection, ctx: &EvalCtx) -> Result<Value, String> {
    if sel.fields.is_empty() {
        return Err("connector selection has no fields".to_string());
    }
    // `$` always resolves to the value originally fed to `apply_selection_to` so method args /
    // alternative paths can reach top-level fields irrespective of the current sub-context. We
    // also reset `@` here because spread/match arms manage `@` themselves; outside of them `@`
    // mirrors the current evaluation value.
    let inner_ctx = EvalCtx {
        selection_root: Some(root),
        at: None,
        ..*ctx
    };
    let mut out = SonicObject::new();
    for nf in &sel.fields {
        if nf.spread {
            // Apollo connect/v0.4 spread (`... path`): evaluate the path and merge the produced
            // object into the surrounding selection result. `null` / non-objects are skipped.
            if let Some(v) = eval_path(Some(root), &nf.path, &inner_ctx) {
                if let Some(obj) = v.as_object() {
                    for (k, val) in obj.iter() {
                        out.insert(object_key_str(k), val.clone());
                    }
                }
            }
            continue;
        }
        let resolved = eval_path(Some(root), &nf.path, &inner_ctx);
        let val = match (resolved, &nf.sub) {
            (Some(v), Some(sub)) => map_with_sub(&v, sub, &inner_ctx)?,
            (Some(v), None) => v,
            // Apollo treats missing paths as `null` in the produced value; downstream
            // GraphQL non-null validation is responsible for rejecting if needed.
            (None, _) => json!(null),
        };
        out.insert(nf.alias.as_str(), val);
    }
    Ok(Value::from(out))
}

fn map_with_sub(v: &Value, sub: &Selection, ctx: &EvalCtx) -> Result<Value, String> {
    if v.is_null() {
        return Ok(json!(null));
    }
    if let Some(arr) = v.as_array() {
        let mut out = Vec::with_capacity(arr.len());
        for el in arr.iter() {
            out.push(apply_selection_to(el, sub, ctx)?);
        }
        return Ok(Value::from(out));
    }
    if v.as_object().is_some() {
        return apply_selection_to(v, sub, ctx);
    }
    Err("sub-selection requires an object or array value".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(args: &'a Value, status: u16) -> EvalCtx<'a> {
        EvalCtx {
            args,
            this: None,
            batch: None,
            status,
            selection_root: None,
            at: None,
            response: None,
        }
    }

    #[test]
    fn parse_basic_pairs_and_eval() {
        let sel = parse_selection("id name").unwrap();
        let v = apply_selection_to(
            &json!({"id": 1, "name": "x"}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(v, json!({"id": 1, "name": "x"}));
    }

    #[test]
    fn parse_alias_with_path_and_dollar_root() {
        let sel = parse_selection("a:$.foo b:$.bar.baz").unwrap();
        let v = apply_selection_to(
            &json!({"foo": 1, "bar": {"baz": "ok"}}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(v, json!({"a": 1, "b": "ok"}));
    }

    #[test]
    fn nested_subblock_maps_arrays() {
        let sel = parse_selection("items: items { id: id name }").unwrap();
        let v = apply_selection_to(
            &json!({"items": [{"id": 1, "name": "a"}, {"id": 2, "name": "b"}]}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(
            v,
            json!({"items": [{"id": 1, "name": "a"}, {"id": 2, "name": "b"}]})
        );
    }

    #[test]
    fn method_first_size_join_default() {
        let sel = parse_selection(
            "first: tags->first size: tags->size joined: tags->joinNotNull(',') alt: missing->default('fallback')",
        )
        .unwrap();
        let v = apply_selection_to(
            &json!({"tags": ["a", null, "b"], "missing": null}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(
            v,
            json!({"first": "a", "size": 3, "joined": "a,b", "alt": "fallback"})
        );
    }

    #[test]
    fn status_match_picks_branch() {
        let sel = parse_selection("ok:$status->match([200,'OK'],[404,'NotFound'],[_,'Other'])")
            .unwrap();
        let v200 = apply_selection_to(&json!({}), &sel, &ctx(&json!({}), 200)).unwrap();
        assert_eq!(v200, json!({"ok": "OK"}));
        let v404 = apply_selection_to(&json!({}), &sel, &ctx(&json!({}), 404)).unwrap();
        assert_eq!(v404, json!({"ok": "NotFound"}));
        let v500 = apply_selection_to(&json!({}), &sel, &ctx(&json!({}), 500)).unwrap();
        assert_eq!(v500, json!({"ok": "Other"}));
    }

    #[test]
    fn coalesce_and_default_dashes() {
        let sel = parse_selection("v: $.a | $.b --- $('fallback')").unwrap();
        let v = apply_selection_to(
            &json!({"a": null, "b": null}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(v, json!({"v": "fallback"}));
        let v2 = apply_selection_to(
            &json!({"a": null, "b": "ok"}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(v2, json!({"v": "ok"}));
    }

    #[test]
    fn args_root_and_optional() {
        let sel = parse_selection("name: $args.name? --- $('anon')").unwrap();
        let v = apply_selection_to(
            &json!({}),
            &sel,
            &EvalCtx {
                args: &json!({"name": "ada"}),
                this: None,
                batch: None,
                status: 200,
                selection_root: None,
                at: None,
                response: None,
            },
        )
        .unwrap();
        assert_eq!(v, json!({"name": "ada"}));
        let v2 = apply_selection_to(
            &json!({}),
            &sel,
            &EvalCtx {
                args: &json!({}),
                this: None,
                batch: None,
                status: 200,
                selection_root: None,
                at: None,
                response: None,
            },
        )
        .unwrap();
        assert_eq!(v2, json!({"name": "anon"}));
    }

    #[test]
    fn bracket_index_in_path() {
        let sel = parse_selection("first: items[0].name").unwrap();
        let v = apply_selection_to(
            &json!({"items": [{"name": "x"}]}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(v, json!({"first": "x"}));
    }

    #[test]
    fn parse_hash_comments_are_stripped() {
        let sel = parse_selection("# this is a comment\nid name # trailing\n").unwrap();
        assert_eq!(sel.fields.len(), 2);
        assert_eq!(sel.fields[0].alias, "id");
        assert_eq!(sel.fields[1].alias, "name");
    }

    #[test]
    fn match_legacy_colon_form() {
        let sel =
            parse_selection("ok: $status->match(200: $('OK'), 404: $('NotFound'), _: $('Other'))")
                .unwrap();
        let v = apply_selection_to(
            &json!({}),
            &sel,
            &EvalCtx {
                args: &json!({}),
                this: None,
                batch: None,
                status: 404,
                selection_root: None,
                at: None,
                response: None,
            },
        )
        .unwrap();
        assert_eq!(v, json!({"ok": "NotFound"}));
    }

    #[test]
    fn methods_keys_values_entries_size_eq_not() {
        let sel = parse_selection(
            "ks: meta->keys vs: meta->values es: meta->entries n: meta->size eq: t->eq($('a')) nx: f->not",
        )
        .unwrap();
        let v = apply_selection_to(
            &json!({"meta": {"a": 1, "b": "x"}, "t": "a", "f": false}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert!(v.get("ks").unwrap().as_array().unwrap().len() == 2);
        assert!(v.get("vs").unwrap().as_array().unwrap().len() == 2);
        assert!(v.get("es").unwrap().as_array().unwrap().len() == 2);
        assert_eq!(v.get("n").unwrap().as_i64().unwrap(), 2);
        assert_eq!(v.get("eq").unwrap().as_bool().unwrap(), true);
        assert_eq!(v.get("nx").unwrap().as_bool().unwrap(), true);
    }

    #[test]
    fn arithmetic_and_comparison_methods() {
        let sel = parse_selection(
            "sum: a->add(2) prod: a->mul($.b) gtv: a->gt(0) maxv: list->max minv: list->min sub: a->sub($.b)",
        )
        .unwrap();
        let v = apply_selection_to(
            &json!({"a": 3, "b": 5, "list": [4, -1, 7, 2]}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(
            v,
            json!({"sum": 5, "prod": 15, "gtv": true, "maxv": 7, "minv": -1, "sub": -2})
        );
    }

    #[test]
    fn string_helpers_and_parsing() {
        let sel = parse_selection(
            "u: name->toUpperCase t: spaced->trim n: digits->parseInt f: dec->parseFloat lo: name->toLowerCase",
        )
        .unwrap();
        let v = apply_selection_to(
            &json!({"name": "Ada", "spaced": "  hi  ", "digits": "42", "dec": "3.5"}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(
            v,
            json!({"u": "ADA", "t": "hi", "n": 42, "f": 3.5, "lo": "ada"})
        );
    }

    #[test]
    fn map_and_filter_methods() {
        let sel = parse_selection(
            "ids: items->map($.id) actives: items->filter($.active) names: items->map($.name)",
        )
        .unwrap();
        let v = apply_selection_to(
            &json!({"items": [
                {"id": 1, "name": "a", "active": true},
                {"id": 2, "name": "b", "active": false},
                {"id": 3, "name": "c", "active": true}
            ]}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(v.get("ids").unwrap(), &json!([1, 2, 3]));
        assert_eq!(v.get("names").unwrap(), &json!(["a", "b", "c"]));
        let actives = v.get("actives").unwrap().as_array().unwrap();
        assert_eq!(actives.iter().count(), 2);
    }

    #[test]
    fn concat_and_logical_helpers() {
        let sel = parse_selection(
            "full: first->concat(' ')->concat($.last) any: a->or($.b) all: a->and($.b) merged: xs->concat($.ys)",
        )
        .unwrap();
        let v = apply_selection_to(
            &json!({"first": "Ada", "last": "Lovelace", "a": false, "b": true, "xs": [1,2], "ys": [3,4]}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(v.get("full").unwrap(), &json!("Ada Lovelace"));
        assert_eq!(v.get("any").unwrap(), &json!(true));
        assert_eq!(v.get("all").unwrap(), &json!(false));
        assert_eq!(v.get("merged").unwrap(), &json!([1, 2, 3, 4]));
    }

    #[test]
    fn spread_match_dispatches_interface_typename() {
        let sel = parse_selection(
            "id title ... type->match(['book', { __typename: 'Book', author: author }], ['movie', { __typename: 'Movie', director: director }])",
        )
        .unwrap();
        let book = apply_selection_to(
            &json!({"id": "b-1", "title": "Hi", "type": "book", "author": "Ada"}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(
            book,
            json!({"id": "b-1", "title": "Hi", "__typename": "Book", "author": "Ada"})
        );
        let movie = apply_selection_to(
            &json!({"id": "m-1", "title": "Mov", "type": "movie", "director": "Lin"}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(
            movie,
            json!({"id": "m-1", "title": "Mov", "__typename": "Movie", "director": "Lin"})
        );
    }

    #[test]
    fn spread_match_union_with_at_catch_all_and_array_join() {
        let sel = parse_selection(
            r#"
            ... resultType->match(
                ["book", { __typename: 'Book', id: id, title: title }],
                ["author", { __typename: 'Author', id: id, name: name }],
                [@, { __typename: 'SearchError', message: ['bad search result type:', resultType]->joinNotNull(' ') }]
            )
            "#,
        )
        .unwrap();
        let book = apply_selection_to(
            &json!({"resultType": "book", "id": "b-1", "title": "T"}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(
            book,
            json!({"__typename": "Book", "id": "b-1", "title": "T"})
        );
        let author = apply_selection_to(
            &json!({"resultType": "author", "id": "a-1", "name": "Ada"}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(
            author,
            json!({"__typename": "Author", "id": "a-1", "name": "Ada"})
        );
        let err = apply_selection_to(
            &json!({"resultType": "movie"}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(
            err,
            json!({"__typename": "SearchError", "message": "bad search result type: movie"})
        );
    }

    #[test]
    fn object_shorthand_in_match_arm() {
        let sel = parse_selection(
            "... type->match(['book', { __typename: 'Book', author }])",
        )
        .unwrap();
        let v = apply_selection_to(
            &json!({"type": "book", "author": "Lin"}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(v, json!({"__typename": "Book", "author": "Lin"}));
    }

    #[test]
    fn extra_methods_sum_avg_split_replace_parsebool_matches_count() {
        let sel = parse_selection(
            "s: nums->sum a: nums->avg c: nums->count parts: csv->split(',') rep: csv->replace(',', ';') ok: flag->parseBool re: digits->matches('^[0-9]+$')",
        )
        .unwrap();
        let v = apply_selection_to(
            &json!({"nums": [1, 2, 3, 4], "csv": "a,b,c", "flag": "yes", "digits": "12345"}),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(v.get("s").unwrap(), &json!(10));
        assert!((v.get("a").unwrap().as_f64().unwrap() - 2.5).abs() < 1e-9);
        assert_eq!(v.get("c").unwrap(), &json!(4));
        assert_eq!(v.get("parts").unwrap(), &json!(["a", "b", "c"]));
        assert_eq!(v.get("rep").unwrap(), &json!("a;b;c"));
        assert_eq!(v.get("ok").unwrap(), &json!(true));
        assert_eq!(v.get("re").unwrap(), &json!(true));
    }

    #[test]
    fn apollo_native_methods_find_contains_in_ne_get_jsonstringify() {
        let sel = parse_selection(
            "first_even: nums->find(@->mod(2)->eq(0)) has_red: colors->contains('red') is_active: status->in('active', 'pending') changed: status->ne('active') third: items->get(2) name: user->get('name') json: payload->jsonStringify",
        )
        .unwrap();
        let v = apply_selection_to(
            &json!({
                "nums": [1, 3, 6, 9],
                "colors": ["red", "blue"],
                "status": "active",
                "items": ["a", "b", "c", "d"],
                "user": { "name": "Ada" },
                "payload": { "k": 1 }
            }),
            &sel,
            &ctx(&json!({}), 200),
        )
        .unwrap();
        assert_eq!(v.get("first_even").unwrap(), &json!(6));
        assert_eq!(v.get("has_red").unwrap(), &json!(true));
        assert_eq!(v.get("is_active").unwrap(), &json!(true));
        assert_eq!(v.get("changed").unwrap(), &json!(false));
        assert_eq!(v.get("third").unwrap(), &json!("c"));
        assert_eq!(v.get("name").unwrap(), &json!("Ada"));
        // jsonStringify produces a JSON string of the object; comparing parsed equivalence keeps
        // the test resilient to key order or whitespace differences.
        let json_str = v.get("json").unwrap().as_str().unwrap();
        let parsed: Value = sonic_rs::from_str(json_str).unwrap();
        assert_eq!(parsed, json!({"k": 1}));
    }

    #[test]
    fn response_headers_variable_resolves() {
        let mut headers_obj = SonicObject::new();
        headers_obj.insert("x-error-id", json!(["abc-123"]));
        let mut response_obj = SonicObject::new();
        response_obj.insert("headers", Value::from(headers_obj));
        let response = Value::from(response_obj);
        let sel = parse_selection("eid: $response.headers.'x-error-id'->first").unwrap();
        let ctx = EvalCtx {
            args: &json!({}),
            this: None,
            batch: None,
            status: 500,
            selection_root: None,
            at: None,
            response: Some(&response),
        };
        let v = apply_selection_to(&json!({}), &sel, &ctx).unwrap();
        assert_eq!(v, json!({"eid": "abc-123"}));
    }

    #[test]
    fn this_and_batch_referenced_in_selection() {
        let sel = parse_selection("id: $this.id total: $batch->size").unwrap();
        let this_v = json!({"id": "u-1"});
        let batch_v = json!([{"id": "u-1"}, {"id": "u-2"}]);
        let v = apply_selection_to(
            &json!({}),
            &sel,
            &EvalCtx {
                args: &json!({}),
                this: Some(&this_v),
                batch: Some(&batch_v),
                status: 200,
                selection_root: None,
                at: None,
                response: None,
            },
        )
        .unwrap();
        assert_eq!(v, json!({"id": "u-1", "total": 2}));
    }
}
