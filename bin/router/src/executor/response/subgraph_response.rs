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

    /// `data`, `errors` and `extensions` written as a body
    pub(crate) fn body(&self) -> Vec<u8> {
        #[derive(serde::Serialize)]
        struct Body<'r, 'a> {
            data: &'r Value<'a>,
            #[serde(skip_serializing_if = "Option::is_none")]
            errors: Option<&'r Vec<GraphQLError>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            extensions: Option<&'r Value<'a>>,
        }
        sonic_rs::to_vec(&Body {
            data: &self.data,
            errors: self.errors.as_ref(),
            extensions: self.extensions.as_ref(),
        })
        .unwrap_or_default()
    }

    /// The response with `body` in place of what was read from the old one, for a reader that
    /// only takes bytes. Anything read from the old body is dropped together with it.
    pub(crate) fn with_body(self, body: Bytes) -> SubgraphResponse<'static> {
        SubgraphResponse {
            data: Value::Null,
            errors: None,
            extensions: None,
            headers: self.headers,
            bytes: Some(body),
            status: self.status,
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

        while let Some(key) = map.next_key::<TopKey>()? {
            match key {
                TopKey::Data => {
                    if data.is_some() {
                        return Err(de::Error::duplicate_field("data"));
                    }
                    data = Some(map.next_value_seed(ValueSeed {
                        custom_scalar_paths: self.custom_scalar_paths,
                        scratch: &mut scratch,
                    })?);
                }
                TopKey::Errors => {
                    if errors.is_some() {
                        return Err(de::Error::duplicate_field("errors"));
                    }
                    errors = Some(map.next_value()?);
                }
                TopKey::Extensions => {
                    if extensions.is_some() {
                        return Err(de::Error::duplicate_field("extensions"));
                    }
                    // Extensions intentionally stay on the structured path.
                    extensions = Some(map.next_value()?);
                }
                TopKey::Other => {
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

/// A top-level key of a subgraph response. A key written with escapes counts as the key it
/// spells, the same way the run reads it.
enum TopKey {
    Data,
    Errors,
    Extensions,
    Other,
}

impl<'de> Deserialize<'de> for TopKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl de::Visitor<'_> for KeyVisitor {
            type Value = TopKey;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a key")
            }
            fn visit_str<E: de::Error>(self, key: &str) -> Result<TopKey, E> {
                Ok(match key {
                    "data" => TopKey::Data,
                    "errors" => TopKey::Errors,
                    "extensions" => TopKey::Extensions,
                    _ => TopKey::Other,
                })
            }
        }
        deserializer.deserialize_str(KeyVisitor)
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
}

// ---------------------------------------------------------------------------
// Reads a subgraph response into cells: a scalar becomes the byte range the subgraph wrote, an
// object a block of cells of its class, a list a run of `items`. Nothing is decoded or
// allocated. Keys are found in the object's class.
//
// It checks the JSON (number grammar, string escapes, control characters, UTF-8), so it never
// forwards something that isn't JSON.

use crate::executor::response::storage::{Arena, Cell, Span, TooLarge, NO_GUESS};
use crate::fast_exec::program::{Key, StoreClass, NO_CLASS};
use std::ops::Range;

/// A body deeper than this is rejected
const MAX_DEPTH: u32 = 250;

/// The key a quoted key with escapes stands for: `"na\u006de"` is `name`
#[cold]
#[inline(never)]
fn escaped_key(keys: &[Key], quoted: &[u8]) -> Option<usize> {
    if !quoted.contains(&b'\\') {
        return None;
    }
    let name: String = sonic_rs::from_slice(quoted).ok()?;
    keys.iter().position(|k| {
        let q = &k.quoted_key[..k.quoted as usize];
        &q[1..q.len() - 1] == name.as_bytes()
    })
}

/// The top-level key that `quoted`, a key written with escapes (`"err\u006frs"`), spells, when
/// it's `data`, `errors` or `extensions`. `None` for any other key.
#[cold]
#[inline(never)]
fn top_level_key(quoted: &[u8]) -> Option<&'static [u8]> {
    let name: String = sonic_rs::from_slice(quoted).ok()?;
    [&b"data"[..], b"errors", b"extensions"]
        .into_iter()
        .find(|k| *k == name.as_bytes())
}

/// Why a body wasn't kept. Kept apart: a response too large for the arena is the router's
/// failure, a malformed body is the subgraph's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyError {
    Malformed,
    TooLarge,
}

impl From<TooLarge> for BodyError {
    #[inline]
    fn from(_: TooLarge) -> Self {
        BodyError::TooLarge
    }
}

type Parse<T> = Result<T, BodyError>;

use BodyError::Malformed;

pub struct ParsedSubgraphBody {
    /// `data`, `Missing` when the body has none
    pub data: Cell,
    /// Where the body's `errors` value is, `start..end`
    pub errors_range: Option<(u32, u32)>,
    /// Where the body's `extensions` value is, `start..end`
    pub extensions_range: Option<(u32, u32)>,
    /// The body's index in the arena
    pub body_id: u32,
}

/// Reads `body` with `data` of class `class`. Fails when it isn't a valid response, or
/// doesn't fit the arena.
pub fn parse_body(
    arena: &mut Arena,
    classes: &[StoreClass],
    widths: &[u16],
    class: u32,
    body: &Bytes,
) -> Parse<ParsedSubgraphBody> {
    let index = arena.add_body(body.clone())?;
    let scratch_len = arena.scratch.len();
    let mut parser = Parser {
        input: body,
        pos: 0,
        depth: 0,
        classes,
        widths,
        arena,
        body: index,
        records: RecordCache::for_body(body),
    };
    let parsed = parser.response(class);
    // a failed parse can leave items behind
    parser.arena.scratch.truncate(scratch_len);
    parsed
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
const ONES: u64 = 0x0101_0101_0101_0101;
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
const HIGH: u64 = 0x8080_8080_8080_8080;

#[inline(always)]
fn load_padded_u64_le(input: &[u8], pos: usize) -> u64 {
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
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
#[inline(always)]
fn first_special_offset(chunk: u64) -> usize {
    let zero = |bytes: u64| bytes.wrapping_sub(ONES) & !bytes & HIGH;
    let quote = zero(chunk ^ (ONES * b'"' as u64));
    let backslash = zero(chunk ^ (ONES * b'\\' as u64));
    let control = chunk.wrapping_sub(ONES * 0x20) & !chunk & HIGH;
    ((quote | backslash | control).trailing_zeros() / 8) as usize
}

/// A parsed object, to copy when the same JSON comes again. Its blocks are contiguous and
/// point only at each other; they're copied, not shared, as later merges write into them.
struct Record<'a> {
    class: u32,
    depth: u32,
    json: &'a [u8],
    cells: Range<usize>,
    items: Range<usize>,
}

/// The objects of a body parsed so far that are worth copying when the same JSON comes again,
/// one per slot. A large body often repeats the same objects (the same entity in many places).
const RECORD_SLOTS: usize = 32;

struct RecordCache<'a> {
    slots: Box<[Option<Record<'a>>; RECORD_SLOTS]>,
    /// How many bytes comparisons may still read. Every comparison is charged, failed ones
    /// too, so a body whose objects only look alike costs at most twice its length to compare.
    compare_budget: usize,
}

impl<'a> RecordCache<'a> {
    /// A smaller body isn't worth the cache
    const MIN_BODY: usize = 4096;
    /// A smaller object is parsed again, its copy wouldn't be cheaper
    const MIN_OBJECT: usize = 128;

    fn for_body(body: &[u8]) -> Option<Self> {
        (body.len() >= Self::MIN_BODY).then(|| RecordCache {
            slots: Box::new([const { None }; RECORD_SLOTS]),
            compare_budget: body.len().saturating_mul(2),
        })
    }

    /// The slot of an object of `class` whose JSON starts with `prefix`
    #[inline(always)]
    fn slot(prefix: u64, class: u32) -> usize {
        let hash = (prefix ^ class as u64).wrapping_mul(0x9e3779b97f4a7c15);
        (hash >> (64 - RECORD_SLOTS.ilog2())) as usize
    }

    /// The record in `slot` for an object of `class` at `depth`, when the budget still allows
    /// comparing it. The comparison is charged here.
    #[inline(always)]
    fn candidate(&mut self, slot: usize, class: u32, depth: u32) -> Option<&Record<'a>> {
        let budget = self.compare_budget;
        let r = self.slots[slot]
            .as_ref()
            .filter(|r| r.class == class && r.depth == depth && r.json.len() <= budget)?;
        self.compare_budget -= r.json.len();
        Some(r)
    }

    /// Forgets every record: their cells changed
    fn clear(&mut self) {
        self.slots.fill_with(|| None);
    }
}

struct Parser<'a, 'p> {
    /// `None` for a body too small for it
    records: Option<RecordCache<'a>>,
    input: &'a [u8],
    pos: usize,
    depth: u32,
    classes: &'p [StoreClass],
    /// Class widths, to merge two keys that share a cell
    widths: &'p [u16],
    arena: &'p mut Arena,
    body: u32,
}

impl<'a, 'p> Parser<'a, 'p> {
    /// A parser that only checks and skips values, it reads nothing into `arena`
    fn validator(input: &'a [u8], arena: &'p mut Arena) -> Self {
        Parser {
            records: None,
            input,
            pos: 0,
            depth: 0,
            classes: &[],
            widths: &[],
            arena,
            body: 0,
        }
    }

    fn response(&mut self, class: u32) -> Parse<ParsedSubgraphBody> {
        let mut parsed = ParsedSubgraphBody {
            data: Cell::Missing,
            errors_range: None,
            extensions_range: None,
            body_id: self.body,
        };
        self.whitespace();
        if self.peek() != Some(b'{') {
            return Err(Malformed);
        }
        self.pos += 1;
        if !self.consume_if_closed(b'}') {
            loop {
                self.whitespace();
                let (start, end) = self.read_key_range().ok_or(Malformed)?;
                self.expect(b':').ok_or(Malformed)?;
                let key = &self.input[start..end];
                let unescaped;
                let key = if key.contains(&b'\\') {
                    unescaped = top_level_key(&self.input[start - 1..end + 1]);
                    unescaped.unwrap_or(key)
                } else {
                    key
                };
                match key {
                    // `value` never gives `Missing`
                    b"data" if parsed.data == Cell::Missing => {
                        parsed.data = self.value(class)?;
                    }
                    b"errors" if parsed.errors_range.is_none() => {
                        self.whitespace();
                        let start = self.pos as u32;
                        self.skip_value().ok_or(Malformed)?;
                        parsed.errors_range = Some((start, self.pos as u32));
                    }
                    b"extensions" if parsed.extensions_range.is_none() => {
                        self.whitespace();
                        let start = self.pos as u32;
                        self.skip_value().ok_or(Malformed)?;
                        parsed.extensions_range = Some((start, self.pos as u32));
                    }
                    b"data" | b"errors" | b"extensions" => return Err(Malformed),
                    _ => self.skip_value().ok_or(Malformed)?,
                }
                if !self.consume_separator_or_end(b'}').ok_or(Malformed)? {
                    break;
                }
            }
        }
        self.whitespace();
        if self.pos == self.input.len() {
            Ok(parsed)
        } else {
            Err(Malformed)
        }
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
    fn consume_separator_or_end(&mut self, close: u8) -> Option<bool> {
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
    fn consume_if_closed(&mut self, close: u8) -> bool {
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
    fn leaf(&mut self) -> Parse<Cell> {
        self.whitespace();
        let start = self.pos;
        match self.peek().ok_or(Malformed)? {
            b'"' => self.string_cell(),
            b'[' => self.list(NO_CLASS),
            // an object where a scalar was asked for (a custom scalar): kept as it came
            b'{' => {
                self.skip_value().ok_or(Malformed)?;
                Ok(self.raw_cell(start))
            }
            b't' => self.literal(b"true", Cell::True).ok_or(Malformed),
            b'f' => self.literal(b"false", Cell::False).ok_or(Malformed),
            b'n' => self.literal(b"null", Cell::Null).ok_or(Malformed),
            b'-' | b'0'..=b'9' => {
                self.number().ok_or(Malformed)?;
                Ok(self.raw_cell(start))
            }
            _ => Err(Malformed),
        }
    }

    /// A value we expect to be an object of `class`, or a list of them.
    fn value(&mut self, class: u32) -> Parse<Cell> {
        if class == NO_CLASS {
            return self.leaf();
        }
        self.whitespace();
        match self.peek().ok_or(Malformed)? {
            b'{' if self.records.is_some() => self.record(class),
            b'{' => self.object(class),
            b'[' => self.list(class),
            _ => self.leaf(),
        }
    }

    /// An object of `class` read through the record cache, which the parser has
    fn record(&mut self, class: u32) -> Parse<Cell> {
        let start = self.pos;
        if self.input.len() - start < RecordCache::MIN_OBJECT {
            return self.object(class);
        }
        let first = self.arena.cells.len();
        let item = self.arena.items.len();
        // A prefix only selects a candidate. Check the entire object and the
        // nesting depth before reusing validation, including the depth limit.
        let prefix = load_padded_u64_le(self.input, start)
            ^ load_padded_u64_le(self.input, start + 8).rotate_left(17);
        let slot = RecordCache::slot(prefix, class);
        let cache = self
            .records
            .as_mut()
            .expect("record() is only called with a cache");
        if let Some(r) = cache.candidate(slot, class, self.depth) {
            if self.input[start..].starts_with(r.json) {
                let first = self.arena.duplicate(r.cells.clone(), r.items.clone())?;
                self.pos += r.json.len();
                return Ok(Cell::Object { class, first });
            }
        }
        let result = self.object(class)?;
        if self.pos - start >= RecordCache::MIN_OBJECT {
            let cache = self
                .records
                .as_mut()
                .expect("record() is only called with a cache");
            cache.slots[slot] = Some(Record {
                class,
                depth: self.depth,
                json: &self.input[start..self.pos],
                cells: first..self.arena.cells.len(),
                items: item..self.arena.items.len(),
            });
        }
        Ok(result)
    }

    fn object(&mut self, class: u32) -> Parse<Cell> {
        self.pos += 1;
        let classes = self.classes;
        let c = &classes[class as usize];
        let first = self.arena.object(c.keys.len())?;
        let result = Cell::Object { class, first };
        if self.consume_if_closed(b'}') {
            return Ok(result);
        }
        self.enter().ok_or(Malformed)?;
        let keys = &c.keys[..];
        // Subgraphs answer fields in the order they were asked, so the key read after this
        // one last time is the likely next one. A class mixes the selections of several
        // requests, so that isn't always the next key in the class.
        // The class's guesses start at `base`: the first is for the object's first key, the
        // one after key `k` at `base + k + 1`. Without a guess, it's the next key in the class.
        let base = c.guesses as usize;
        let slot_after = |key: usize| base + key + 1;
        let mut slot = base;
        loop {
            let next = match self.arena.guesses[slot] {
                NO_GUESS => slot - base,
                g => g as usize,
            };
            if let Some(key) = keys.get(next).filter(|k| self.at_key_colon(k)) {
                self.pos += key.quoted as usize + 1;
                slot = slot_after(next);
                self.field(key, first, next)?;
            } else {
                self.whitespace();
                let word = load_padded_u64_le(self.input, self.pos);
                let found = match keys.get(next) {
                    Some(k) if self.starts_with_key(word, k) => Some(next),
                    _ => keys.iter().position(|k| self.starts_with_key(word, k)),
                };
                match found {
                    Some(at) => {
                        let key = &keys[at];
                        self.arena.guesses[slot] = at as u16;
                        slot = slot_after(at);
                        self.pos += key.quoted as usize;
                        self.expect(b':').ok_or(Malformed)?;
                        self.field(key, first, at)?;
                    }
                    None => {
                        // a key we didn't ask for, or one written with escapes
                        let (key_start, key_end) = self.read_key_range().ok_or(Malformed)?;
                        self.expect(b':').ok_or(Malformed)?;
                        match escaped_key(keys, &self.input[key_start - 1..key_end + 1]) {
                            Some(at) => self.field(&keys[at], first, at)?,
                            None => self.skip_value().ok_or(Malformed)?,
                        }
                    }
                }
            }
            if !self.consume_separator_or_end(b'}').ok_or(Malformed)? {
                self.depth -= 1;
                return Ok(result);
            }
        }
    }

    #[inline(always)]
    fn string_cell(&mut self) -> Parse<Cell> {
        let start = self.pos;
        if self.string().ok_or(Malformed)? {
            return self.unescaped_name(start);
        }
        Ok(self.raw_cell(start))
    }

    /// Reads a field's value, after its key (the `index`th of the object at `first`), into
    /// its cell
    #[inline]
    fn field(&mut self, key: &Key, first: u32, index: usize) -> Parse<()> {
        // A quote unambiguously starts a scalar. Avoid recursing through
        // value() for the common compact JSON spelling.
        let value = if self.peek() == Some(b'"') {
            self.string_cell()?
        } else {
            self.value(key.child)?
        };
        if key.cell as usize == index {
            self.arena.cells[first as usize + index] = value;
        } else {
            self.aliased(first as usize + key.cell as usize, value);
        }
        Ok(())
    }

    /// A field aliased per type shares its plain key's cell: merges the two
    #[cold]
    #[inline(never)]
    fn aliased(&mut self, at: usize, value: Cell) {
        // Merging can modify a previously recorded child in place.
        if let Some(cache) = &mut self.records {
            cache.clear();
        }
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
        word & key.key_mask == key.key_colon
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

    fn list(&mut self, object: u32) -> Parse<Cell> {
        self.pos += 1;
        if self.consume_if_closed(b']') {
            return Ok(Cell::List { start: 0, len: 0 });
        }
        self.enter().ok_or(Malformed)?;
        let mark = self.arena.scratch.len();
        loop {
            let value = self.value(object)?;
            self.arena.scratch.push(value);
            if !self.consume_separator_or_end(b']').ok_or(Malformed)? {
                break;
            }
        }
        self.depth -= 1;
        Ok(self.arena.finish_list(mark)?)
    }

    /// Checks a value without keeping it.
    fn skip_value(&mut self) -> Option<()> {
        self.whitespace();
        let close = match self.peek()? {
            b'{' => b'}',
            b'[' => b']',
            b'"' => return self.string().map(|_| ()),
            b't' => return self.literal(b"true", ()),
            b'f' => return self.literal(b"false", ()),
            b'n' => return self.literal(b"null", ()),
            b'-' | b'0'..=b'9' => return self.number(),
            _ => return None,
        };
        self.pos += 1;
        if self.consume_if_closed(close) {
            return Some(());
        }
        self.enter()?;
        loop {
            if close == b'}' {
                self.whitespace();
                self.read_key_range()?;
                self.expect(b':')?;
            }
            self.skip_value()?;
            if !self.consume_separator_or_end(close)? {
                break;
            }
        }
        self.depth -= 1;
        Some(())
    }

    /// A key, as the range between its quotes. A key with escapes is checked like any string;
    /// it never matches a field of the class (those have none), so it's skipped or kept raw.
    fn read_key_range(&mut self) -> Option<(usize, usize)> {
        if self.peek() != Some(b'"') {
            return None;
        }
        let start = self.pos + 1;
        let (end, escaped) = self.scan_string_end()?;
        if escaped {
            check_escapes(&self.input[start..end])?;
        }
        Some((start, end))
    }

    /// Checks a string and moves past it. `true` when it has escapes.
    #[inline]
    fn string(&mut self) -> Option<bool> {
        let start = self.pos + 1;
        let (end, escaped) = self.scan_string_end()?;
        if escaped {
            check_escapes(&self.input[start..end])?;
        }
        Some(escaped)
    }

    /// The string at `start` with escapes: one that's a name unescaped (`"Us\u0065r"`) is kept
    /// as `"User"`, in a body of its own, so type names and enum values compare as bytes
    /// everywhere. Others stay as written.
    #[cold]
    #[inline(never)]
    fn unescaped_name(&mut self, start: usize) -> Parse<Cell> {
        let raw = self.raw_cell(start);
        let Ok(text) = sonic_rs::from_slice::<String>(&self.input[start..self.pos]) else {
            return Ok(raw);
        };
        let mut chars = text.bytes();
        let name = chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == b'_');
        if !name {
            return Ok(raw);
        }
        let body = self
            .arena
            .add_body(Bytes::from(format!("\"{text}\"").into_bytes()))?;
        Ok(Cell::Raw(Span {
            body,
            start: 0,
            len: text.len() as u32 + 2,
        }))
    }

    /// Finds the end of the string at `pos` and moves past its closing quote. Returns where
    /// the closing quote is, and whether there are escapes. Checks control characters and
    /// UTF-8: two 8 byte steps for short
    /// strings, then memchr and a check pass the compiler vectorizes. (A single 8 byte SWAR
    /// pass for every length was 7–12% slower in the router's benchmarks.)
    fn scan_string_end(&mut self) -> Option<(usize, bool)> {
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

    /// Checks a number and moves past it. It rejects one that doesn't fit in an f64.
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
        let integer_len = self.pos - start;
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
        if exponent || integer_len > 300 {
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

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
#[inline(always)]
fn chunk16(input: &[u8], pos: usize) -> (usize, bool) {
    let a = load_padded_u64_le(input, pos);
    let at = first_special_offset(a);
    if at < 8 {
        return (at, a & HIGH != 0);
    }
    let b = load_padded_u64_le(input, pos + 8);
    (8 + first_special_offset(b), (a | b) & HIGH != 0)
}

/// The x86_64 `chunk16`: SSE2, which every x86_64 CPU has
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn chunk16(input: &[u8], pos: usize) -> (usize, bool) {
    let Some(bytes) = input.get(pos..pos + 16) else {
        let mut padded = [0u8; 16];
        let rest = input.get(pos..).unwrap_or_default();
        padded[..rest.len()].copy_from_slice(rest);
        return chunk16(&padded, 0);
    };
    // SAFETY: 16 bytes in bounds, SSE2 is part of x86_64
    unsafe {
        use std::arch::x86_64::*;
        let v = _mm_loadu_si128(bytes.as_ptr().cast());
        let found = _mm_movemask_epi8(specials_x86(v)) as u32;
        let high = _mm_movemask_epi8(v) as u32;
        if found == 0 {
            return (16, high != 0);
        }
        let at = found.trailing_zeros();
        (at as usize, high & ((1u32 << at) - 1) != 0)
    }
}

/// 0xff in the lanes of quotes, backslashes and control bytes
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn specials_x86(v: std::arch::x86_64::__m128i) -> std::arch::x86_64::__m128i {
    use std::arch::x86_64::*;
    // SSE2 compares are signed: `max(v, 0x1f) == 0x1f` is the unsigned `v < 0x20`
    let control = _mm_cmpeq_epi8(_mm_max_epu8(v, _mm_set1_epi8(0x1f)), _mm_set1_epi8(0x1f));
    let quote = _mm_cmpeq_epi8(v, _mm_set1_epi8(b'"' as i8));
    let backslash = _mm_cmpeq_epi8(v, _mm_set1_epi8(b'\\' as i8));
    _mm_or_si128(_mm_or_si128(quote, backslash), control)
}

/// The x86_64 `scan`, the same one pass as the aarch64 one, in SSE2
#[cfg(target_arch = "x86_64")]
#[inline]
fn scan(input: &[u8], mut pos: usize, high: &mut u8) -> Option<usize> {
    use std::arch::x86_64::*;
    // SAFETY: every load reads 16 bytes that are in bounds, SSE2 is part of x86_64
    unsafe {
        let mut acc = _mm_setzero_si128();
        while pos + 32 <= input.len() {
            let a = _mm_loadu_si128(input.as_ptr().add(pos).cast());
            let b = _mm_loadu_si128(input.as_ptr().add(pos + 16).cast());
            acc = _mm_or_si128(acc, _mm_or_si128(a, b));
            let found = _mm_movemask_epi8(specials_x86(a)) as u32
                | (_mm_movemask_epi8(specials_x86(b)) as u32) << 16;
            if found != 0 {
                *high |= if _mm_movemask_epi8(acc) != 0 { 0x80 } else { 0 };
                return Some(pos + found.trailing_zeros() as usize);
            }
            pos += 32;
        }
        *high |= if _mm_movemask_epi8(acc) != 0 { 0x80 } else { 0 };
    }
    scan_tail(input, pos, high)
}

/// The first quote, backslash or control byte at or after `pos`, in one pass. ORs the bytes
/// it looked at into `high`, for the non-ASCII check; that can take in a few bytes past the
/// one it found, which only means the UTF-8 check runs when it didn't have to.
/// (`memchr2` and a separate check pass read every byte twice, which was 4% slower.)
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

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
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

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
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
                let unit = hex4(bytes.get(at + 2..at + 6)?)?;
                bytes = &bytes[at + 6..];
                // a surrogate only in a high + low pair: a lone one isn't a character
                match unit {
                    0xD800..=0xDBFF => {
                        let low = bytes.strip_prefix(b"\\u").and_then(|b| hex4(b.get(..4)?))?;
                        if !(0xDC00..=0xDFFF).contains(&low) {
                            return None;
                        }
                        bytes = &bytes[6..];
                    }
                    0xDC00..=0xDFFF => return None,
                    _ => {}
                }
            }
            _ => return None,
        }
    }
    Some(())
}

/// The value of 4 hex digits
fn hex4(hex: &[u8]) -> Option<u16> {
    std::str::from_utf8(hex)
        .ok()
        .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
        .and_then(|h| u16::from_str_radix(h, 16).ok())
}

/// Whether a body read later has errors, `None` when the run would fail it: not one JSON
/// object, a top-level key twice, `errors` that isn't a list of errors, or neither `data` nor
/// `errors`. Keys are read as the run reads them, escapes and all; `data` itself isn't read.
/// For a check the run's own read comes after (capture, the circuit breaker).
pub fn body_has_errors(body: &[u8]) -> Option<bool> {
    let (mut data, mut errors, mut extensions) = (None, None, false);
    let mut valid = true;
    let end = object_entries_end(body, |key, start, end| {
        let value = &body[start as usize..end as usize];
        let quoted;
        let key = if key.contains(&b'\\') {
            quoted = [&b"\""[..], key, b"\""].concat();
            top_level_key(&quoted).unwrap_or(key)
        } else {
            key
        };
        match key {
            b"data" => {
                valid &= data.is_none();
                data = Some(value != b"null");
            }
            b"errors" => {
                valid &= errors.is_none();
                let read = sonic_rs::from_slice::<Vec<GraphQLError>>(value);
                valid &= read.is_ok();
                errors = Some(read.is_ok_and(|errors| !errors.is_empty()));
            }
            b"extensions" => {
                valid &= !extensions;
                extensions = true;
            }
            _ => {}
        }
    })?;
    let rest_blank = body[end..].iter().all(u8::is_ascii_whitespace);
    (valid && rest_blank && (data == Some(true) || errors.is_some()))
        .then_some(errors == Some(true))
}

/// Calls `f(key, start, end)` for each entry of the JSON object `input` (the key without its
/// quotes, the value's range). `None` when it isn't a valid object.
pub fn object_entries(input: &[u8], f: impl FnMut(&[u8], u32, u32)) -> Option<()> {
    object_entries_end(input, f).map(|_| ())
}

/// `object_entries`, giving where the object ends (just past its closing brace)
fn object_entries_end(input: &[u8], mut f: impl FnMut(&[u8], u32, u32)) -> Option<usize> {
    u32::try_from(input.len()).ok()?;
    let mut arena = Arena::default();
    let mut p = Parser::validator(input, &mut arena);
    p.whitespace();
    p.expect(b'{')?;
    if p.consume_if_closed(b'}') {
        return Some(p.pos);
    }
    loop {
        p.whitespace();
        let (ks, ke) = p.read_key_range()?;
        p.expect(b':')?;
        p.whitespace();
        let start = p.pos;
        p.skip_value()?;
        f(&input[ks..ke], start as u32, p.pos as u32);
        if !p.consume_separator_or_end(b'}')? {
            return Some(p.pos);
        }
    }
}

/// Calls `f(item)` for each item of the JSON array `input`.
pub fn array_items(input: &[u8], mut f: impl FnMut(&[u8])) -> Option<()> {
    let mut arena = Arena::default();
    let mut p = Parser::validator(input, &mut arena);
    p.whitespace();
    p.expect(b'[')?;
    if p.consume_if_closed(b']') {
        return Some(());
    }
    loop {
        p.whitespace();
        let start = p.pos;
        p.skip_value()?;
        f(&input[start..p.pos]);
        if !p.consume_separator_or_end(b']')? {
            return Some(());
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::query_planner::planner::plan_nodes::CustomScalarPaths;

    /// A cached object is copied with its references moved, and an alias merge drops the cache
    #[test]
    fn cached_objects_are_copied_and_alias_merges_drop_them() {
        use super::{parse_body, Arena, Cell, Key, StoreClass, NO_CLASS, NO_GUESS};
        use crate::fast_exec::program::NO_FIELD;
        let class = |keys: Vec<Key>, guesses: u32| StoreClass {
            keys: keys.into(),
            typename: NO_FIELD,
            guesses,
        };
        // `child__A` is `child` aliased per type: it shares its cell
        let classes = [
            class(vec![Key::new("items", 1, 0)], 0),
            class(vec![Key::new("child", 2, 0), Key::new("child__A", 2, 0)], 2),
            class(
                vec![
                    Key::new("s", NO_CLASS, 0),
                    Key::new("n", NO_CLASS, 1),
                    Key::new("m", NO_CLASS, 2),
                ],
                5,
            ),
        ];
        let widths = [1, 2, 3];
        let child = format!(r#"{{"s":"{}","n":1}}"#, "x".repeat(150));
        let aliased = format!(r#"{{"child":{child},"child__A":{{"m":2}}}}"#);
        let plain = format!(r#"{{"child":{child}}}"#);
        let body = format!(r#"{{"data":{{"items":[{aliased},{plain},{plain}]}}}}"#);
        let body = bytes::Bytes::from(format!("{body:<4096}"));
        let mut arena = Arena::default();
        arena.guesses = vec![NO_GUESS; 9];
        let parsed = parse_body(&mut arena, &classes, &widths, 0, &body).unwrap();
        let Cell::Object { first: root, .. } = parsed.data else {
            panic!("no data");
        };
        let Cell::List { start, len: 3 } = arena.cells[root as usize] else {
            panic!("no items");
        };
        let child_of = |n: u32| {
            let Cell::Object { first, .. } = arena.items[(start + n) as usize] else {
                panic!("no item");
            };
            let Cell::Object { first, .. } = arena.cells[first as usize] else {
                panic!("no child");
            };
            &arena.cells[first as usize..first as usize + 3]
        };
        assert_ne!(child_of(0)[2], Cell::Missing);
        // the child recorded before the alias merge isn't reused with its `m`
        assert_eq!(child_of(1)[2], Cell::Missing);
        // the same spans in a block of its own: the copy, not a second parse
        assert_eq!(child_of(2), child_of(1));
        assert!(!std::ptr::eq(child_of(2), child_of(1)));
    }

    /// `chunk16` and `scan` against a byte by byte loop, at every offset of mixed inputs
    #[test]
    fn string_scans_find_what_a_loop_finds() {
        let special = |b: u8| b == b'"' || b == b'\\' || b < 0x20;
        let alphabet = [
            b'a', b'z', b' ', b'"', b'\\', 0x01, 0x1f, 0x7f, 0x80, 0xc3, 0xa9, 0xff,
        ];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for len in 0..90 {
            for _ in 0..40 {
                let input: Vec<u8> = (0..len)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        // mostly plain bytes, so specials land at every distance
                        match seed % 16 {
                            0..=9 => b'a' + (seed % 26) as u8,
                            n => alphabet[(n as usize + (seed >> 8) as usize) % alphabet.len()],
                        }
                    })
                    .collect();
                for pos in 0..=len {
                    // past the end reads as a control byte
                    let byte = |i: usize| input.get(i).copied().unwrap_or(0);
                    let at = (0..16).find(|&i| special(byte(pos + i))).unwrap_or(16);
                    let high = (0..at).any(|i| byte(pos + i) >= 0x80);
                    assert_eq!(
                        super::chunk16(&input, pos),
                        (at, high),
                        "{input:?} at {pos}"
                    );

                    let found = (pos..len).find(|&i| special(input[i]));
                    let mut seen = 0;
                    assert_eq!(
                        super::scan(&input, pos, &mut seen),
                        found,
                        "{input:?} at {pos}"
                    );
                    let end = found.unwrap_or(len);
                    if input[pos..end].iter().any(|&b| b >= 0x80) {
                        assert!(seen >= 0x80, "{input:?} at {pos}");
                    }
                }
            }
        }
    }

    #[test]
    fn body_has_errors_looks_at_top_level_errors() {
        let has = |s: &str| super::body_has_errors(s.as_bytes()) == Some(true);
        assert!(has(r#"{"data":null,"errors":[{"message":"x"}]}"#));
        assert!(!has(r#"{"data":{"a":1}}"#));
        assert!(!has(r#"{"data":{"a":1},"errors":[ ]}"#));
        assert!(!has(r#"{"data":{"errors":["x"]}}"#));
        assert!(!has(r#"{"data":{"a":"\"errors\""}}"#));
        let read = |s: &str| super::body_has_errors(s.as_bytes());
        assert_eq!(read(r#"{"data":{"a":1}}"#), Some(false));
        assert_eq!(read(r#"{"data":{"a":1},"errors":[]}"#), Some(false));
        assert_eq!(
            read(r#"{"data":null,"errors":[{"message":"x"}]}"#),
            Some(true)
        );
        assert_eq!(read(r#"{"data":{"a":1}"#), None);
        assert_eq!(read("<html>"), None);
        assert_eq!(read("{}"), None);
        assert_eq!(read(r#"{"data":null}"#), None);
        assert_eq!(read(r#"{"data":{},"errors":{}}"#), None);
        assert_eq!(read(r#"{"data":{}}junk"#), None);
        assert_eq!(read("{\"data\":{}}\n"), Some(false));
        // as the run reads them: escaped keys, a key twice, `errors` that aren't errors
        assert_eq!(
            read(r#"{"data":{"a":null},"err\u006frs":[{"message":"x"}]}"#),
            Some(true)
        );
        assert_eq!(read(r#"{"d\u0061ta":{"a":1}}"#), Some(false));
        assert_eq!(read(r#"{"data":{"a":1},"data":{"a":2}}"#), None);
        assert_eq!(read(r#"{"data":{"a":1},"errors":[1]}"#), None);
        assert_eq!(read(r#"{"data":{"a":1},"errors":null}"#), None);
        assert_eq!(read(r#"{"data":null,"errors":[]}"#), Some(false));
    }

    #[test]
    fn structured_reader_reads_escaped_keys() {
        let body = r#"{"d\u0061ta":{"a":1},"err\u006frs":[{"message":"x"}]}"#;
        let response =
            super::SubgraphResponse::deserialize_from_bytes(bytes::Bytes::from(body), None)
                .unwrap();
        assert!(!response.data.is_null());
        assert_eq!(response.errors.map(|e| e.len()), Some(1));
        let null = r#"{"data":{"a":1},"errors":null}"#;
        assert!(
            super::SubgraphResponse::deserialize_from_bytes(bytes::Bytes::from(null), None)
                .is_err()
        );
    }

    #[test]
    fn surrogate_escapes_come_in_pairs() {
        let check = |s: &str| super::check_escapes(s.as_bytes()).is_some();
        assert!(check(r"a\ud83d\ude00b"));
        assert!(check(r"\u00e9\n"));
        assert!(!check(r"a\ud800b"));
        assert!(!check(r"a\ude00b"));
        assert!(!check(r"\ud83d\u0041"));
        assert!(!check(r"\ud83d"));
    }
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
}
