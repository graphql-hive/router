use core::fmt;
use std::sync::Arc;

use crate::query_planner::planner::plan_nodes::CustomScalarPaths;
use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use serde::{
    de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor},
    Deserialize,
};
use sonic_rs::LazyValue;

use crate::executor::{
    executors::error::SubgraphExecutorError,
    response::{
        graphql_error::GraphQLError,
        shaped::{parse_response, ResponseShape},
        value::{DeserializeScratch, ScratchSeed, Value},
    },
};

#[derive(Debug, Default)]
pub struct SubgraphResponse<'a> {
    pub data: Value<'a>,
    pub errors: Option<Vec<GraphQLError>>,
    pub extensions: Option<Value<'a>>,
    pub headers: Option<Arc<HeaderMap>>,
    pub bytes: Option<Bytes>,
    pub status: Option<StatusCode>,
}

impl SubgraphResponse<'_> {
    pub fn append_error(&mut self, error: GraphQLError) {
        if let Some(errors) = &mut self.errors {
            errors.push(error);
        } else {
            self.errors = Some(vec![error]);
        }
    }
}

impl<'de> de::Deserialize<'de> for SubgraphResponse<'de> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_subgraph_response_with_paths(deserializer, &EMPTY_CUSTOM_SCALAR_PATHS)
    }
}

static EMPTY_CUSTOM_SCALAR_PATHS: CustomScalarPaths = CustomScalarPaths {
    children: std::collections::BTreeMap::new(),
    terminal: false,
    group_suffixed: false,
};

struct SubgraphResponseSeed<'a> {
    custom_scalar_paths: &'a CustomScalarPaths,
}

impl<'a, 'de> DeserializeSeed<'de> for SubgraphResponseSeed<'a> {
    type Value = SubgraphResponse<'de>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_subgraph_response_with_paths(deserializer, self.custom_scalar_paths)
    }
}

fn deserialize_subgraph_response_with_paths<'a, 'de, D>(
    deserializer: D,
    custom_scalar_paths: &'a CustomScalarPaths,
) -> Result<SubgraphResponse<'de>, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer.deserialize_map(SubgraphResponseVisitor {
        custom_scalar_paths,
    })
}

struct SubgraphResponseVisitor<'a> {
    custom_scalar_paths: &'a CustomScalarPaths,
}

impl<'a, 'de> Visitor<'de> for SubgraphResponseVisitor<'a> {
    type Value = SubgraphResponse<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a GraphQL response object with data, errors, and extensions fields")
    }

    fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
    where
        M: MapAccess<'de>,
    {
        let mut data = None;
        let mut errors = None;
        let mut scratch = DeserializeScratch::default();
        let mut extensions = None;

        while let Some(key) = map.next_key::<&str>()? {
            match key {
                "data" => {
                    if data.is_some() {
                        return Err(de::Error::duplicate_field("data"));
                    }
                    data = Some(map.next_value_seed(ValueSeed {
                        custom_scalar_paths: self.custom_scalar_paths,
                        scratch: &mut scratch,
                    })?);
                }
                "errors" => {
                    if errors.is_some() {
                        return Err(de::Error::duplicate_field("errors"));
                    }
                    errors = Some(map.next_value()?);
                }
                "extensions" => {
                    if extensions.is_some() {
                        return Err(de::Error::duplicate_field("extensions"));
                    }
                    // Extensions intentionally stay on the structured path.
                    extensions = Some(map.next_value()?);
                }
                _ => {
                    let _ = map.next_value::<de::IgnoredAny>()?;
                }
            }
        }

        Ok(SubgraphResponse {
            data: data.unwrap_or(Value::Null),
            errors,
            extensions,
            headers: None,
            bytes: None,
            status: None,
        })
    }
}

struct ValueSeed<'a, 's, 'de> {
    custom_scalar_paths: &'a CustomScalarPaths,
    scratch: &'s mut DeserializeScratch<'de>,
}

impl<'de> DeserializeSeed<'de> for ValueSeed<'_, '_, 'de> {
    type Value = Value<'de>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_value_with_paths(deserializer, self.custom_scalar_paths, self.scratch)
    }
}

fn deserialize_value_with_paths<'de, D>(
    deserializer: D,
    custom_scalar_paths: &CustomScalarPaths,
    scratch: &mut DeserializeScratch<'de>,
) -> Result<Value<'de>, D::Error>
where
    D: Deserializer<'de>,
{
    if custom_scalar_paths.is_empty() {
        return ScratchSeed(scratch).deserialize(deserializer);
    }

    if custom_scalar_paths.terminal {
        let raw = LazyValue::deserialize(deserializer)?;
        return Ok(Value::RawJson(raw.as_raw_cow()));
    }

    deserializer.deserialize_any(PathAwareValueVisitor {
        custom_scalar_paths,
        scratch,
    })
}

struct PathAwareValueVisitor<'a, 's, 'de> {
    custom_scalar_paths: &'a CustomScalarPaths,
    scratch: &'s mut DeserializeScratch<'de>,
}

impl<'de> Visitor<'de> for PathAwareValueVisitor<'_, '_, 'de> {
    type Value = Value<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Value::I64(value))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Value::U64(value))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        Ok(Value::F64(value))
    }

    fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Value::String(value.into()))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Value::String(value.to_owned().into()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Value::String(value.into()))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let start = self.scratch.elements_start();
        while let Some(elem) = seq.next_element_seed(ValueSeed {
            custom_scalar_paths: self.custom_scalar_paths,
            scratch: &mut *self.scratch,
        })? {
            self.scratch.push_element(elem);
        }
        Ok(self.scratch.finish_array(start))
    }

    fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
    where
        M: MapAccess<'de>,
    {
        let start = self.scratch.entries_start();
        while let Some(key) = map.next_key::<&'de str>()? {
            let value = match self.custom_scalar_paths.child(key) {
                Some(child_paths) if !child_paths.is_empty() => map.next_value_seed(ValueSeed {
                    custom_scalar_paths: child_paths,
                    scratch: &mut *self.scratch,
                })?,
                _ => map.next_value_seed(ScratchSeed(&mut *self.scratch))?,
            };
            self.scratch.push_entry(key, value);
        }
        Ok(self.scratch.finish_object(start))
    }
}

impl<'a> SubgraphResponse<'a> {
    pub fn deserialize_from_bytes(
        bytes: Bytes,
        custom_scalar_paths: Option<&CustomScalarPaths>,
    ) -> Result<SubgraphResponse<'static>, SubgraphExecutorError> {
        let bytes_ref: &[u8] = &bytes;

        // SAFETY: The byte slice `bytes_ref` is transmuted to `'static`.
        // This is safe because the returned `SubgraphResponse` stores the `bytes` (Arc-backed
        // reference-counted buffer) in its `bytes` field, keeping the underlying data alive as
        // long as the `SubgraphResponse` does. The `data` field of `SubgraphResponse` contains
        // values that borrow from this buffer, creating a self-referential struct, which is why
        // `unsafe` is required.
        let bytes_ref: &'static [u8] = unsafe { std::mem::transmute(bytes_ref) };
        let mut deserializer = sonic_rs::Deserializer::from_slice(bytes_ref);

        SubgraphResponseSeed {
            custom_scalar_paths: custom_scalar_paths.unwrap_or(&EMPTY_CUSTOM_SCALAR_PATHS),
        }
        .deserialize(&mut deserializer)
        .map_err(|e| SubgraphExecutorError::ResponseDeserializationFailure(e, None))
        .and_then(|mut resp: SubgraphResponse<'static>| {
            deserializer
                .end()
                .map_err(|e| SubgraphExecutorError::ResponseDeserializationFailure(e, None))?;
            resp.bytes = Some(bytes);

            if resp.data.is_null() && resp.errors.is_none() {
                return Err(SubgraphExecutorError::MalformedResponse(None));
            }

            Ok(resp)
        })
    }

    pub fn deserialize_with_shape(
        bytes: Bytes,
        shape: &ResponseShape,
        custom_scalar_paths: Option<&CustomScalarPaths>,
    ) -> Result<SubgraphResponse<'static>, SubgraphExecutorError> {
        // SAFETY: same as in `deserialize_from_bytes`, the response keeps `bytes` alive
        let bytes_ref: &'static [u8] = unsafe { std::mem::transmute::<&[u8], _>(&bytes) };
        let Some(parsed) = parse_response(bytes_ref, shape) else {
            return Self::deserialize_from_bytes(bytes, custom_scalar_paths);
        };
        if parsed.data.is_null() && parsed.errors.is_none() {
            return Err(SubgraphExecutorError::MalformedResponse(None));
        }
        Ok(SubgraphResponse {
            data: parsed.data,
            errors: parsed.errors,
            extensions: parsed.extensions,
            headers: None,
            bytes: Some(bytes),
            status: None,
        })
    }
}

// ---------------------------------------------------------------------------
// Reads a subgraph response into cells: a scalar becomes the byte range the subgraph wrote, an
// object a block of cells of its class, a list a run of `items`. Nothing is decoded or
// allocated. (The indexed pipeline's parser; keys are found in the object's class instead of
// a per-fetch shape.)
//
// It checks the JSON (number grammar, string escapes, control characters, UTF-8), so it never
// forwards something that isn't JSON.

use crate::executor::response::storage::{Arena, Cell, Span, NO_GUESS};
use crate::fast_exec::program::{Class, Key, NO_CLASS};

/// A body deeper than this is rejected
const MAX_DEPTH: u32 = 250;

pub struct ParsedBody {
    /// `data`, `Missing` when the body has none
    pub data: Cell,
    /// Where the body's `errors` value is, `start..end`
    pub errors: Option<(u32, u32)>,
    /// Where the body's `extensions` value is, `start..end`
    pub extensions: Option<(u32, u32)>,
    /// The body's index in the arena
    pub body: u32,
}

/// Reads `body` with `data` of class `class`. `None` when it isn't a valid response.
pub fn parse_body(
    arena: &mut Arena,
    classes: &[Class],
    widths: &[u16],
    class: u32,
    body: &Bytes,
) -> Option<ParsedBody> {
    let index = arena.bodies.len() as u32;
    arena.bodies.push(body.clone());
    let scratch = arena.scratch.len();
    let mut parser = Parser {
        input: body,
        pos: 0,
        depth: 0,
        classes,
        widths,
        arena,
        body: index,
    };
    let parsed = parser.response(class);
    // a failed parse can leave items behind
    parser.arena.scratch.truncate(scratch);
    parsed
}

#[cfg(not(target_arch = "aarch64"))]
const ONES: u64 = 0x0101_0101_0101_0101;
#[cfg(not(target_arch = "aarch64"))]
const HIGH: u64 = 0x8080_8080_8080_8080;

#[inline(always)]
fn word(input: &[u8], pos: usize) -> u64 {
    match input.get(pos..pos + 8) {
        Some(bytes) => u64::from_le_bytes(bytes.try_into().expect("8 bytes")),
        None => {
            let mut first = [0; 8];
            let rest = input.get(pos..).unwrap_or_default();
            first[..rest.len()].copy_from_slice(rest);
            u64::from_le_bytes(first)
        }
    }
}

/// The index of the first quote, backslash or control byte in the chunk, 8 when none.
#[cfg(not(target_arch = "aarch64"))]
#[inline(always)]
fn special(chunk: u64) -> usize {
    let zero = |bytes: u64| bytes.wrapping_sub(ONES) & !bytes & HIGH;
    let quote = zero(chunk ^ (ONES * b'"' as u64));
    let backslash = zero(chunk ^ (ONES * b'\\' as u64));
    let control = chunk.wrapping_sub(ONES * 0x20) & !chunk & HIGH;
    ((quote | backslash | control).trailing_zeros() / 8) as usize
}

struct Parser<'a, 'p> {
    input: &'a [u8],
    pos: usize,
    depth: u32,
    classes: &'p [Class],
    /// Class widths, to merge two keys that share a cell
    widths: &'p [u16],
    arena: &'p mut Arena,
    body: u32,
}

impl Parser<'_, '_> {
    fn response(&mut self, class: u32) -> Option<ParsedBody> {
        let mut parsed = ParsedBody {
            data: Cell::Missing,
            errors: None,
            extensions: None,
            body: self.body,
        };
        let mut data = false;
        self.whitespace();
        if self.peek() != Some(b'{') {
            return None;
        }
        self.pos += 1;
        if !self.empty(b'}') {
            loop {
                self.whitespace();
                let (start, end) = self.key()?;
                self.expect(b':')?;
                match &self.input[start..end] {
                    b"data" if !data => {
                        data = true;
                        parsed.data = self.value(class)?;
                    }
                    b"errors" if parsed.errors.is_none() => {
                        self.whitespace();
                        let start = self.pos as u32;
                        self.skip_value()?;
                        parsed.errors = Some((start, self.pos as u32));
                    }
                    b"extensions" if parsed.extensions.is_none() => {
                        self.whitespace();
                        let start = self.pos as u32;
                        self.skip_value()?;
                        parsed.extensions = Some((start, self.pos as u32));
                    }
                    b"data" | b"errors" | b"extensions" => return None,
                    _ => self.skip_value()?,
                }
                if !self.more(b'}')? {
                    break;
                }
            }
        }
        self.whitespace();
        (self.pos == self.input.len()).then_some(parsed)
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    #[inline]
    fn whitespace(&mut self) {
        while let Some(b' ' | b'\n' | b'\r' | b'\t') = self.peek() {
            self.pos += 1;
        }
    }

    #[inline]
    fn expect(&mut self, byte: u8) -> Option<()> {
        if self.peek() != Some(byte) {
            self.whitespace();
            if self.peek() != Some(byte) {
                return None;
            }
        }
        self.pos += 1;
        Some(())
    }

    #[inline]
    fn more(&mut self, close: u8) -> Option<bool> {
        let mut byte = self.peek()?;
        if byte != b',' && byte != close {
            self.whitespace();
            byte = self.peek()?;
        }
        self.pos += 1;
        match byte {
            b',' => Some(true),
            _ if byte == close => Some(false),
            _ => None,
        }
    }

    #[inline]
    fn empty(&mut self, close: u8) -> bool {
        self.whitespace();
        let empty = self.peek() == Some(close);
        self.pos += empty as usize;
        empty
    }

    #[inline]
    fn enter(&mut self) -> Option<()> {
        self.depth += 1;
        (self.depth <= MAX_DEPTH).then_some(())
    }

    #[inline]
    fn raw_cell(&self, start: usize) -> Cell {
        Cell::Raw(Span {
            body: self.body,
            start: start as u32,
            len: (self.pos - start) as u32,
        })
    }

    /// A value where the query has no object: a scalar, or a list of them
    fn leaf(&mut self) -> Option<Cell> {
        self.whitespace();
        let start = self.pos;
        match self.peek()? {
            b'"' => {
                self.string()?;
                Some(self.raw_cell(start))
            }
            b'[' => self.list(NO_CLASS),
            // an object where a scalar was asked for (a custom scalar): kept as it came
            b'{' => {
                self.skip_value()?;
                Some(self.raw_cell(start))
            }
            b't' => self.literal(b"true", Cell::True),
            b'f' => self.literal(b"false", Cell::False),
            b'n' => self.literal(b"null", Cell::Null),
            b'-' | b'0'..=b'9' => {
                self.number()?;
                Some(self.raw_cell(start))
            }
            _ => None,
        }
    }

    /// A value we expect to be an object of `class`, or a list of them.
    fn value(&mut self, class: u32) -> Option<Cell> {
        if class == NO_CLASS {
            return self.leaf();
        }
        self.whitespace();
        match self.peek()? {
            b'{' => self.object(class),
            b'[' => self.list(class),
            _ => self.leaf(),
        }
    }

    fn object(&mut self, class: u32) -> Option<Cell> {
        self.pos += 1;
        let classes = self.classes;
        let c = &classes[class as usize];
        let first = self.arena.object(c.keys.len());
        let result = Cell::Object { class, first };
        if self.empty(b'}') {
            return Some(result);
        }
        self.enter()?;
        let keys = &c.keys[..];
        // subgraphs answer in the order asked: try the key that came after the last one the
        // last time (a class mixes selections, so it's not always the next one in the class)
        let base = c.guesses as usize;
        let mut slot = base;
        loop {
            let next = match self.arena.guesses[slot] {
                NO_GUESS => slot - base,
                g => g as usize,
            };
            if let Some(key) = keys.get(next).filter(|k| self.at_key_colon(k)) {
                self.pos += key.quoted as usize + 1;
                slot = base + next + 1;
                self.field(key, first, next)?;
            } else {
                self.whitespace();
                let word = word(self.input, self.pos);
                let found = match keys.get(next) {
                    Some(k) if self.starts_with_key(word, k) => Some(next),
                    _ => keys.iter().position(|k| self.starts_with_key(word, k)),
                };
                match found {
                    Some(at) => {
                        let key = &keys[at];
                        self.arena.guesses[slot] = at as u16;
                        slot = base + at + 1;
                        self.pos += key.quoted as usize;
                        self.expect(b':')?;
                        self.field(key, first, at)?;
                    }
                    None => {
                        // a key we didn't ask for
                        self.key()?;
                        self.expect(b':')?;
                        self.skip_value()?;
                    }
                }
            }
            if !self.more(b'}')? {
                self.depth -= 1;
                return Some(result);
            }
        }
    }

    /// Reads a field's value, after its key (the `index`th of the object at `first`), into
    /// its cell
    #[inline]
    fn field(&mut self, key: &Key, first: u32, index: usize) -> Option<()> {
        let value = self.value(key.child)?;
        if key.cell as usize == index {
            self.arena.cells[first as usize + index] = value;
        } else {
            self.aliased(first as usize + key.cell as usize, value);
        }
        Some(())
    }

    /// A field aliased per type shares its plain key's cell: merges the two
    #[cold]
    #[inline(never)]
    fn aliased(&mut self, at: usize, value: Cell) {
        match self.arena.merge(self.widths, self.arena.cells[at], value) {
            Some(v) => self.arena.cells[at] = v,
            None if self.arena.cells[at] == Cell::Missing => self.arena.cells[at] = value,
            None => {}
        }
    }

    /// Whether the input at `pos` is the key's `"key":`
    #[inline(always)]
    fn at_key_colon(&self, key: &Key) -> bool {
        if key.key_colon == 0 {
            return false;
        }
        let Some(bytes) = self.input.get(self.pos..self.pos + 16) else {
            return false;
        };
        let word = u128::from_le_bytes(bytes.try_into().expect("16 bytes"));
        let len = key.quoted as usize + 1;
        word & (u128::MAX >> (128 - 8 * len)) == key.key_colon
    }

    /// Whether the input at `pos` starts with the key, quoted
    #[inline(always)]
    fn starts_with_key(&self, word: u64, key: &Key) -> bool {
        let len = key.quoted as usize;
        if len <= 8 {
            return word & (u64::MAX >> (64 - 8 * len)) == key.prefix;
        }
        word == key.prefix
            && self
                .input
                .get(self.pos + 8..self.pos + len)
                .is_some_and(|rest| rest == &key.quoted_key[8..])
    }

    fn list(&mut self, object: u32) -> Option<Cell> {
        self.pos += 1;
        if self.empty(b']') {
            return Some(Cell::List { start: 0, len: 0 });
        }
        self.enter()?;
        let mark = self.arena.scratch.len();
        loop {
            let value = self.value(object)?;
            self.arena.scratch.push(value);
            if !self.more(b']')? {
                break;
            }
        }
        self.depth -= 1;
        let start = self.arena.items.len() as u32;
        let len = (self.arena.scratch.len() - mark) as u32;
        let arena = &mut *self.arena;
        arena.items.extend_from_slice(&arena.scratch[mark..]);
        arena.scratch.truncate(mark);
        Some(Cell::List { start, len })
    }

    /// Checks a value without keeping it.
    fn skip_value(&mut self) -> Option<()> {
        self.whitespace();
        let close = match self.peek()? {
            b'{' => b'}',
            b'[' => b']',
            b'"' => return self.string(),
            b't' => return self.literal(b"true", ()),
            b'f' => return self.literal(b"false", ()),
            b'n' => return self.literal(b"null", ()),
            b'-' | b'0'..=b'9' => return self.number(),
            _ => return None,
        };
        self.pos += 1;
        if self.empty(close) {
            return Some(());
        }
        self.enter()?;
        loop {
            if close == b'}' {
                self.whitespace();
                self.key()?;
                self.expect(b':')?;
            }
            self.skip_value()?;
            if !self.more(close)? {
                break;
            }
        }
        self.depth -= 1;
        Some(())
    }

    /// A key, as the range between its quotes. A key with escapes is checked like any string;
    /// it never matches a field of the shape (those have none), so it's skipped or kept raw.
    /// (The shaped parser gives up on one and lets sonic read the whole body.)
    fn key(&mut self) -> Option<(usize, usize)> {
        if self.peek() != Some(b'"') {
            return None;
        }
        let start = self.pos + 1;
        let (end, escaped) = self.string_end()?;
        if escaped {
            check_escapes(&self.input[start..end])?;
        }
        Some((start, end))
    }

    /// Checks a string and moves past it.
    #[inline]
    fn string(&mut self) -> Option<()> {
        let start = self.pos + 1;
        let (end, escaped) = self.string_end()?;
        if escaped {
            check_escapes(&self.input[start..end])?;
        }
        Some(())
    }

    /// Finds the end of the string at `pos` and moves past its closing quote. Returns where
    /// the closing quote is, and whether there are escapes. Checks control characters and
    /// UTF-8, the same way `shaped::Parser::raw_string` does: two 8 byte steps for short
    /// strings, then memchr and a check pass the compiler vectorizes. (A single 8 byte SWAR
    /// pass for every length was 7–12% slower on the bench op and ct.)
    fn string_end(&mut self) -> Option<(usize, bool)> {
        let start = self.pos + 1;
        let mut end = start;
        let mut escaped = false;
        let mut non_ascii = false;
        let mut first = true;
        loop {
            if first {
                // most strings are short: one 16 byte step, then the long scan
                first = false;
                let (at, high) = chunk16(self.input, end);
                non_ascii |= high;
                end += at;
                if at == 16 {
                    continue;
                }
            } else {
                let mut high = 0;
                end = scan(self.input, end, &mut high)?;
                non_ascii |= high >= 0x80;
            }
            match *self.input.get(end)? {
                b'"' => break,
                b'\\' => {
                    escaped = true;
                    end += 2;
                }
                _ => return None,
            }
        }
        if (non_ascii || escaped) && std::str::from_utf8(&self.input[start..end]).is_err() {
            return None;
        }
        self.pos = end + 1;
        Some((end, escaped))
    }

    fn literal<T>(&mut self, word: &[u8], value: T) -> Option<T> {
        if !self.input[self.pos..].starts_with(word) {
            return None;
        }
        self.pos += word.len();
        Some(value)
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while let Some(b'0'..=b'9') = self.peek() {
            self.pos += 1;
        }
        self.pos - start
    }

    /// Checks a number and moves past it. Like the shaped parser, it rejects one that doesn't
    /// fit in an f64.
    fn number(&mut self) -> Option<()> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek()? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                self.digits();
            }
            _ => return None,
        }
        let integer_digits = self.pos - start;
        let mut exponent = false;
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if self.digits() == 0 {
                return None;
            }
        }
        if let Some(b'e' | b'E') = self.peek() {
            self.pos += 1;
            if let Some(b'+' | b'-') = self.peek() {
                self.pos += 1;
            }
            if self.digits() == 0 {
                return None;
            }
            exponent = true;
        }
        // only an exponent or a very long integer part can go past f64::MAX
        if exponent || integer_digits > 300 {
            // SAFETY: only ASCII digits, signs, a dot and an exponent
            let text = unsafe { std::str::from_utf8_unchecked(&self.input[start..self.pos]) };
            let float: f64 = text.parse().ok()?;
            if !float.is_finite() {
                return None;
            }
        }
        Some(())
    }
}

/// Where the first quote, backslash or control byte is in the 16 bytes at `pos` (16 when
/// none), and whether any byte before it is non-ASCII. Past the end of the input reads as a
/// control byte.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn chunk16(input: &[u8], pos: usize) -> (usize, bool) {
    use std::arch::aarch64::*;
    let Some(bytes) = input.get(pos..pos + 16) else {
        let mut padded = [0u8; 16];
        let rest = input.get(pos..).unwrap_or_default();
        padded[..rest.len()].copy_from_slice(rest);
        return chunk16(&padded, 0);
    };
    // SAFETY: 16 bytes in bounds
    unsafe {
        let v = vld1q_u8(bytes.as_ptr());
        let special = vorrq_u8(
            vorrq_u8(
                vceqq_u8(v, vdupq_n_u8(b'"')),
                vceqq_u8(v, vdupq_n_u8(b'\\')),
            ),
            vcltq_u8(v, vdupq_n_u8(0x20)),
        );
        let found = nibbles(special);
        let high = nibbles(vcgeq_u8(v, vdupq_n_u8(0x80)));
        if found == 0 {
            return (16, high != 0);
        }
        let zeros = found.trailing_zeros();
        // the high bits of the bytes before the special one
        (zeros as usize / 4, high & ((1u64 << zeros) - 1) != 0)
    }
}

/// 4 bits per byte of a mask, see the ARM blog post "Porting x86 vector bitmask optimizations
/// to Arm NEON"
#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn nibbles(mask: std::arch::aarch64::uint8x16_t) -> u64 {
    use std::arch::aarch64::*;
    vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(
        mask,
    ))))
}

#[cfg(not(target_arch = "aarch64"))]
#[inline(always)]
fn chunk16(input: &[u8], pos: usize) -> (usize, bool) {
    let a = word(input, pos);
    let at = special(a);
    if at < 8 {
        return (at, a & HIGH != 0);
    }
    let b = word(input, pos + 8);
    (8 + special(b), (a | b) & HIGH != 0)
}

/// The first quote, backslash or control byte at or after `pos`, in one pass. ORs the bytes
/// it looked at into `high`, for the non-ASCII check; that can take in a few bytes past the
/// one it found, which only means the UTF-8 check runs when it didn't have to.
/// (`memchr2` and a separate check pass read every byte twice: 4% slower on ct.)
#[cfg(target_arch = "aarch64")]
#[inline]
fn scan(input: &[u8], mut pos: usize, high: &mut u8) -> Option<usize> {
    use std::arch::aarch64::*;
    // a lane per byte, 0xff where the byte is special
    #[inline(always)]
    unsafe fn specials(v: uint8x16_t) -> uint8x16_t {
        vorrq_u8(
            vorrq_u8(
                vceqq_u8(v, vdupq_n_u8(b'"')),
                vceqq_u8(v, vdupq_n_u8(b'\\')),
            ),
            vcltq_u8(v, vdupq_n_u8(0x20)),
        )
    }
    // SAFETY: every load reads 16 bytes that are in bounds
    unsafe {
        let mut acc = vdupq_n_u8(0);
        while pos + 32 <= input.len() {
            let a = vld1q_u8(input.as_ptr().add(pos));
            let b = vld1q_u8(input.as_ptr().add(pos + 16));
            acc = vorrq_u8(acc, vorrq_u8(a, b));
            let (ma, mb) = (specials(a), specials(b));
            // a narrowing shift makes the mask one u64: cheaper to test than a max across lanes
            if nibbles(vorrq_u8(ma, mb)) != 0 {
                *high |= vmaxvq_u8(acc);
                let found = nibbles(ma);
                return Some(if found != 0 {
                    pos + (found.trailing_zeros() / 4) as usize
                } else {
                    pos + 16 + (nibbles(mb).trailing_zeros() / 4) as usize
                });
            }
            pos += 32;
        }
        *high |= vmaxvq_u8(acc);
    }
    scan_tail(input, pos, high)
}

#[cfg(not(target_arch = "aarch64"))]
#[inline]
fn scan(input: &[u8], pos: usize, high: &mut u8) -> Option<usize> {
    let end = pos + memchr::memchr2(b'"', b'\\', input.get(pos..)?)?;
    let (low, max) = input[pos..end]
        .iter()
        .fold((u8::MAX, 0u8), |(low, high), &byte| {
            (low.min(byte), high.max(byte))
        });
    *high |= max;
    if low < 0x20 {
        // a control byte before the end: point at it, the caller rejects it
        return input[pos..end]
            .iter()
            .position(|&b| b < 0x20)
            .map(|at| pos + at);
    }
    Some(end)
}

#[cfg(target_arch = "aarch64")]
fn scan_tail(input: &[u8], mut pos: usize, high: &mut u8) -> Option<usize> {
    while let Some(&byte) = input.get(pos) {
        if byte == b'"' || byte == b'\\' || byte < 0x20 {
            return Some(pos);
        }
        *high |= byte;
        pos += 1;
    }
    None
}

/// Checks the escapes of a string, without the quotes: each is one of `"\/bfnrt` or `u` and
/// four hex digits.
fn check_escapes(mut bytes: &[u8]) -> Option<()> {
    while let Some(at) = memchr::memchr(b'\\', bytes) {
        match bytes.get(at + 1)? {
            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => bytes = &bytes[at + 2..],
            b'u' => {
                let hex = bytes.get(at + 2..at + 6)?;
                if !hex.iter().all(u8::is_ascii_hexdigit) {
                    return None;
                }
                bytes = &bytes[at + 6..];
            }
            _ => return None,
        }
    }
    Some(())
}

/// Calls `f(key, start, end)` for each entry of the JSON object `input` (the key without its
/// quotes, the value's range). `None` when it isn't a valid object.
pub fn object_entries(input: &[u8], mut f: impl FnMut(&[u8], u32, u32)) -> Option<()> {
    let mut arena = Arena::default();
    let mut p = Parser {
        input,
        pos: 0,
        depth: 0,
        classes: &[],
        widths: &[],
        arena: &mut arena,
        body: 0,
    };
    p.whitespace();
    p.expect(b'{')?;
    if p.empty(b'}') {
        return Some(());
    }
    loop {
        p.whitespace();
        let (ks, ke) = p.key()?;
        p.expect(b':')?;
        p.whitespace();
        let start = p.pos;
        p.skip_value()?;
        f(&input[ks..ke], start as u32, p.pos as u32);
        if !p.more(b'}')? {
            return Some(());
        }
    }
}

/// Calls `f(item)` for each item of the JSON array `input`.
pub fn array_items(input: &[u8], mut f: impl FnMut(&[u8])) -> Option<()> {
    let mut arena = Arena::default();
    let mut p = Parser {
        input,
        pos: 0,
        depth: 0,
        classes: &[],
        widths: &[],
        arena: &mut arena,
        body: 0,
    };
    p.whitespace();
    p.expect(b'[')?;
    if p.empty(b']') {
        return Some(());
    }
    loop {
        p.whitespace();
        let start = p.pos;
        p.skip_value()?;
        f(&input[start..p.pos]);
        if !p.more(b']')? {
            return Some(());
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::query_planner::planner::plan_nodes::CustomScalarPaths;
    use crate::query_planner::{
        graph::PlannerOverrideContext,
        planner::{plan_nodes::PlanNode, Planner},
        utils::{
            cancellation::CancellationToken,
            parsing::{parse_operation, parse_schema},
        },
    };
    use bytes::Bytes;

    use crate::executor::response::value::Value;

    #[test]
    fn deserialize_response_without_data_with_errors_with_extensions() {
        let json_response = r#"
        {
            "errors": [
                {
                    "message": "Random error from subgraph",
                    "extensions":{
                        "statusCode": 400
                    }
                }
            ]
        }"#;

        let response: super::SubgraphResponse =
            sonic_rs::from_str(json_response).expect("Failed to deserialize");

        assert!(response.data.is_null());
        let errors = response.errors.as_ref().unwrap();
        insta::assert_snapshot!(sonic_rs::to_string_pretty(&errors).unwrap(), @r###"
        [
          {
            "message": "Random error from subgraph",
            "extensions": {
              "statusCode": 400
            }
          }
        ]"###);
    }

    #[test]
    fn deserializes_custom_scalar_data_field_as_raw_json() {
        let mut paths = CustomScalarPaths::default();
        paths.insert_path(["labels"]);

        let response = super::SubgraphResponse::deserialize_from_bytes(
            Bytes::from_static(br#"{"data":{"labels":{"generic.learnMore.button\t":"Learn more"}},"extensions":{"statusCode":200}}"#),
            Some(&paths),
        )
        .unwrap();

        let data = response.data.as_object().unwrap();
        assert!(matches!(data[0].1, Value::RawJson(_)));

        let extensions = response.extensions.unwrap();
        assert!(matches!(extensions, Value::Object(_)));
    }

    #[test]
    fn deserializes_mixed_sibling_paths_with_only_marked_path_as_raw_json() {
        let mut paths = CustomScalarPaths::default();
        paths.insert_path(["custom"]);

        let response = super::SubgraphResponse::deserialize_from_bytes(
            Bytes::from_static(
                br#"{
                    "data": {
                        "custom": {
                            "generic.learnMore.button\t": "Learn more"
                        },
                        "plain": {
                            "message": "hello",
                            "nested": {
                                "count": 1
                            }
                        }
                    }
                }"#,
            ),
            Some(&paths),
        )
        .unwrap();

        let data = response.data.as_object().unwrap();

        let custom = data
            .iter()
            .find(|(key, _)| *key == "custom")
            .unwrap()
            .1
            .as_raw_json()
            .expect("custom path should deserialize as raw json");
        assert!(custom.contains("\"generic.learnMore.button\\t\""));
        assert!(custom.contains("\"Learn more\""));

        let plain = data
            .iter()
            .find(|(key, _)| *key == "plain")
            .unwrap()
            .1
            .as_object()
            .expect("plain path should stay structured");
        let message = plain
            .iter()
            .find(|(key, _)| *key == "message")
            .unwrap()
            .1
            .as_str();
        assert_eq!(message, Some("hello"));

        let nested = plain
            .iter()
            .find(|(key, _)| *key == "nested")
            .unwrap()
            .1
            .as_object()
            .expect("nested object should stay structured");
        assert!(matches!(nested[0].1, Value::U64(1)));
    }

    #[test]
    fn custom_and_builtin_scalar_sharing_response_path() {
        let schema = parse_schema(
            r#"
            schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION) {
              query: Query
            }

            directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
            directive @join__field(
              graph: join__Graph
              requires: join__FieldSet
              provides: join__FieldSet
              type: String
              external: Boolean
              override: String
              usedOverridden: Boolean
            ) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
            directive @join__graph(name: String!, url: String!) on ENUM_VALUE
            directive @join__implements(
              graph: join__Graph!
              interface: String!
            ) repeatable on OBJECT | INTERFACE
            directive @join__type(
              graph: join__Graph!
              key: join__FieldSet
              extension: Boolean! = false
              resolvable: Boolean! = true
              isInterfaceObject: Boolean! = false
            ) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
            directive @join__unionMember(
              graph: join__Graph!
              member: String!
            ) repeatable on UNION
            directive @link(
              url: String
              as: String
              for: link__Purpose
              import: [link__Import]
            ) repeatable on SCHEMA

            scalar join__FieldSet
            scalar link__Import

            enum join__Graph {
              TEST @join__graph(name: "test", url: "http://example.com/graphql")
            }

            enum link__Purpose {
              SECURITY
              EXECUTION
            }

            scalar JSONBlob @join__type(graph: TEST)

            interface InterfaceThing @join__type(graph: TEST) {
              id: ID! @join__field(graph: TEST)
            }

            type JsonInterfaceThing implements InterfaceThing
              @join__type(graph: TEST)
              @join__implements(graph: TEST, interface: "InterfaceThing") {
              id: ID! @join__field(graph: TEST)
              meta: JSONBlob @join__field(graph: TEST)
            }

            type StringInterfaceThing implements InterfaceThing
              @join__type(graph: TEST)
              @join__implements(graph: TEST, interface: "InterfaceThing") {
              id: ID! @join__field(graph: TEST)
              meta: String @join__field(graph: TEST)
            }

            type JsonUnionThing @join__type(graph: TEST) {
              meta: JSONBlob @join__field(graph: TEST)
            }

            type StringUnionThing @join__type(graph: TEST) {
              meta: String @join__field(graph: TEST)
            }

            union UnionThing
              @join__type(graph: TEST)
              @join__unionMember(graph: TEST, member: "JsonUnionThing")
              @join__unionMember(graph: TEST, member: "StringUnionThing") = JsonUnionThing | StringUnionThing

            type Query @join__type(graph: TEST) {
              interfaceThing: InterfaceThing @join__field(graph: TEST)
              unionThing: UnionThing @join__field(graph: TEST)
            }
            "#,
        );
        let planner = Planner::new_from_supergraph(&schema, Default::default()).expect("planner");
        let operation = parse_operation(
            r#"
            {
              interfaceThing {
                __typename
                ... on JsonInterfaceThing {
                  meta
                }
                ... on StringInterfaceThing {
                  meta
                }
              }
              unionThing {
                __typename
                ... on JsonUnionThing {
                  meta
                }
                ... on StringUnionThing {
                  meta
                }
              }
            }
            "#,
        );
        let normalized = crate::query_planner::ast::normalization::normalize_operation(
            planner.supergraph(),
            &operation,
            None,
        )
        .expect("normalized operation");
        let plan = planner
            .plan_from_normalized_operation(
                normalized.executable_operation(),
                PlannerOverrideContext::default(),
                &CancellationToken::new(),
            )
            .expect("query plan");

        insta::assert_snapshot!(format!("{}", plan), @r#"
        QueryPlan {
          Fetch(service: "test") {
            {
              interfaceThing {
                __typename
                ... on JsonInterfaceThing {
                  meta
                }
                ... on StringInterfaceThing {
                  _internal_qp_alias_0: meta
                }
              }
              unionThing {
                __typename
                ... on JsonUnionThing {
                  meta
                }
                ... on StringUnionThing {
                  _internal_qp_alias_0: meta
                }
              }
            }
          },
        },
        "#);

        let plan = plan.into_executable(planner.supergraph());
        let custom_scalar_paths =
            find_fetch_custom_scalar_paths(plan.node(), "test").expect("custom scalar paths");

        let interface_paths = custom_scalar_paths
            .children
            .get("interfaceThing")
            .expect("interfaceThing paths");
        assert!(
            interface_paths
                .children
                .get("meta")
                .is_some_and(|path| path.terminal),
            "json interface branch should keep a terminal custom-scalar path"
        );
        assert!(!interface_paths
            .children
            .contains_key("_internal_qp_alias_0"));

        let union_paths = custom_scalar_paths
            .children
            .get("unionThing")
            .expect("unionThing paths");
        assert!(
            union_paths
                .children
                .get("meta")
                .is_some_and(|path| path.terminal),
            "json union branch should keep a terminal custom-scalar path"
        );
        assert!(!union_paths.children.contains_key("_internal_qp_alias_0"));

        let response = super::SubgraphResponse::deserialize_from_bytes(
            Bytes::from_static(
                br#"{
                    "data": {
                        "interfaceThing": {
                            "__typename": "StringInterfaceThing",
                            "_internal_qp_alias_0": "interface string"
                        },
                        "unionThing": {
                            "__typename": "JsonUnionThing",
                            "meta": {
                                "union.key\t": "union value"
                            }
                        }
                    }
                }"#,
            ),
            Some(custom_scalar_paths),
        )
        .unwrap();

        let data = response.data.as_object().unwrap();

        let interface_thing = data
            .iter()
            .find(|(key, _)| *key == "interfaceThing")
            .unwrap()
            .1
            .as_object()
            .expect("interfaceThing should stay structured");
        let interface_meta = interface_thing
            .iter()
            .find(|(key, _)| *key == "_internal_qp_alias_0")
            .unwrap()
            .1
            .as_str();
        assert_eq!(interface_meta, Some("interface string"));

        let union_thing = data
            .iter()
            .find(|(key, _)| *key == "unionThing")
            .unwrap()
            .1
            .as_object()
            .expect("unionThing should stay structured");
        let union_meta = union_thing
            .iter()
            .find(|(key, _)| *key == "meta")
            .unwrap()
            .1
            .as_raw_json()
            .expect("json union branch should deserialize as raw json");
        assert!(union_meta.contains("union.key\\t"));
    }

    fn find_fetch_custom_scalar_paths<'a>(
        node: Option<&'a PlanNode>,
        service_name: &str,
    ) -> Option<&'a CustomScalarPaths> {
        match node? {
            PlanNode::Fetch(fetch) if fetch.service_name == service_name => {
                fetch.custom_scalar_paths.as_ref()
            }
            PlanNode::BatchFetch(fetch) if fetch.service_name == service_name => {
                fetch.custom_scalar_paths.as_ref()
            }
            PlanNode::Sequence(sequence) => sequence
                .nodes
                .iter()
                .find_map(|node| find_fetch_custom_scalar_paths(Some(node), service_name)),
            PlanNode::Parallel(parallel) => parallel
                .nodes
                .iter()
                .find_map(|node| find_fetch_custom_scalar_paths(Some(node), service_name)),
            PlanNode::Flatten(flatten) => {
                find_fetch_custom_scalar_paths(Some(&flatten.node), service_name)
            }
            _ => None,
        }
    }
}
