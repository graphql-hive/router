use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
    time::Duration,
};

#[cfg(feature = "aws-lc-rs")]
use aws_lc_rs::digest;
#[cfg(not(feature = "aws-lc-rs"))]
use ring::digest;

use crate::query_planner::planner::plan_nodes::CustomScalarPaths;
use async_trait::async_trait;
use futures::stream::BoxStream;
use http::{HeaderMap, Uri};
use sonic_rs::Value;

use crate::executor::{
    executors::error::SubgraphExecutorError, plugin_context::PluginRequestState,
    response::subgraph_response::SubgraphResponse,
};

#[async_trait]
pub trait SubgraphExecutor {
    fn executor_name(&self) -> &str;

    fn endpoint(&self) -> &Uri;

    async fn execute<'a>(
        &self,
        execution_request: SubgraphExecutionRequest<'a>,
        timeout: Option<Duration>,
        plugin_req_state: Option<&'a PluginRequestState<'a>>,
    ) -> Result<SubgraphResponse<'static>, SubgraphExecutorError>;

    async fn subscribe<'a>(
        &self,
        execution_request: SubgraphExecutionRequest<'a>,
        timeout: Option<Duration>,
    ) -> Result<
        BoxStream<'static, Result<SubgraphResponse<'static>, SubgraphExecutorError>>,
        SubgraphExecutorError,
    >;

    fn to_boxed_arc<'a>(self) -> Arc<Box<dyn SubgraphExecutor + Send + Sync + 'a>>
    where
        Self: Sized + Send + Sync + 'a,
    {
        Arc::new(Box::new(self))
    }
}

pub type SubgraphExecutorType =
    dyn crate::executor::executors::common::SubgraphExecutor + Send + Sync;

pub type SubgraphExecutorBoxedArc = Arc<Box<SubgraphExecutorType>>;

pub type SubgraphRequestExtensions = HashMap<String, Value>;

/// Identifies the inbound connection context that may be reused across GraphQL operations.
///
/// The hash covers the request method, path, selected inbound headers, and schema checksum. It
/// deliberately excludes operation data, variables, and extensions so different operations from
/// the same authenticated connection context can share an initialized subgraph connection.
///
/// This type can be used as a connection pool key.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ConnectionFingerprint(u64);

impl ConnectionFingerprint {
    /// Wraps a hash produced from connection-scoped request inputs.
    pub fn from_hash(hash: u64) -> Self {
        Self(hash)
    }
}

/// Identifies one complete inbound GraphQL request for in-flight request deduplication.
///
/// The hash extends a [`ConnectionFingerprint`] with the normalized operation, variables, and
/// extensions hashes. Identical values may share one execution and its response. Different
/// operations therefore have different request fingerprints even when they are eligible to share
/// the same pooled connection.
///
/// This type is used only for request deduplication and must not be used as a connection pool key.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct InboundRequestFingerprint(u64);

impl InboundRequestFingerprint {
    /// Wraps a hash produced from a connection fingerprint and operation-scoped inputs.
    pub fn from_hash(hash: u64) -> Self {
        Self(hash)
    }
}

/// A request to a subgraph. Plugins read what it sends with `query()`, `variables()`,
/// `operation_name()`, `extensions()` and `body()`; they can change the headers, the operation
/// name (`set_operation_name`) and add extensions (`add_request_extensions_field`), not the
/// query, the variables or the body.
#[derive(Clone)]
pub struct SubgraphExecutionRequest<'a> {
    /// Holds the query string to be executed.
    /// The query string contains an anonymous GraphQL document.
    /// The name is during execution at `document_name_write_pos` position in the query string.
    pub(crate) query: &'a str,
    pub document_name_write_pos: usize,
    pub dedupe: bool,
    pub(crate) operation_name: Option<String>,
    // TODO: variables could be stringified before even executing the request
    pub(crate) variables: Option<HashMap<&'a str, &'a sonic_rs::Value>>,
    pub headers: HeaderMap,
    pub(crate) raw_variable_values: Option<Vec<(&'a str, Vec<u8>)>>,
    pub(crate) extensions: Option<SubgraphRequestExtensions>,
    /// The fields the response has, to read it faster
    pub custom_scalar_paths: Option<&'a CustomScalarPaths>,
    /// Identifies an existing pooled connection that may execute this request.
    ///
    /// `None` disables pooled lookup and preserves the request's normal transport behavior.
    pub connection_fingerprint: Option<ConnectionFingerprint>,
    /// The plan's query and its cached hash for APQ. Only used while `query` is that query.
    pub query_hash: Option<(&'a str, &'a QueryHash)>,
    /// Only a query is sent again after an error, a mutation may have run already.
    pub is_query: bool,
    /// A body the caller built (the fast pipeline): sent as it is, without APQ
    pub(crate) body: Option<Vec<u8>>,
    /// Hand the response body back unread, in `SubgraphResponse::bytes`
    pub unparsed_body: bool,
}

/// SHA-256 (hex) of a plan's query, computed on first use.
#[derive(Debug, Clone, Default)]
pub struct QueryHash(OnceLock<Box<[u8; 64]>>);

impl QueryHash {
    pub fn get(&self, query: &str) -> &str {
        let hex = self.0.get_or_init(|| Box::new(sha256_hex_bytes([query])));
        std::str::from_utf8(&hex[..]).expect("hex is ASCII")
    }
}

pub fn sha256_hex<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let hex = sha256_hex_bytes(parts);
    std::str::from_utf8(&hex).expect("hex is ASCII").to_string()
}

fn sha256_hex_bytes<'a>(parts: impl IntoIterator<Item = &'a str>) -> [u8; 64] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut context = digest::Context::new(&digest::SHA256);
    for part in parts {
        context.update(part.as_bytes());
    }
    let mut hex = [0u8; 64];
    for (i, byte) in context.finish().as_ref().iter().enumerate() {
        hex[i * 2] = HEX[(byte >> 4) as usize];
        hex[i * 2 + 1] = HEX[(byte & 0xf) as usize];
    }
    hex
}

impl SubgraphExecutionRequest<'_> {
    /// The operation text, read from the prebuilt body when there is one
    pub fn query(&self) -> std::borrow::Cow<'_, str> {
        match &self.body {
            Some(body) if self.query.is_empty() => body_query(body)
                .map(|(_, query)| query.into())
                .unwrap_or_default(),
            _ => self.query.into(),
        }
    }

    /// The variables sent with the operation, read from the prebuilt body when there is one.
    /// Parsed on every call, keep the result if you need it more than once.
    pub fn variables(&self) -> HashMap<String, Value> {
        if let Some(body) = &self.body {
            return body_variables(body);
        }
        let mut variables: HashMap<String, Value> = self
            .variables
            .iter()
            .flatten()
            .map(|(name, value)| (name.to_string(), (*value).clone()))
            .collect();
        for (name, json) in self.raw_variable_values.iter().flatten() {
            if let Ok(value) = sonic_rs::from_slice(json) {
                variables.insert(name.to_string(), value);
            }
        }
        variables
    }

    /// The operation's name, read from the prebuilt body when there is one
    pub fn operation_name(&self) -> Option<std::borrow::Cow<'_, str>> {
        if let Some(name) = &self.operation_name {
            return Some(name.as_str().into());
        }
        use sonic_rs::JsonValueTrait;
        let body = self.body.as_ref()?;
        let name = sonic_rs::get(body.as_slice(), &["operationName"]).ok()?;
        name.as_str().map(|n| n.to_string().into())
    }

    /// Renames the operation: `operationName` and the name in the query text
    pub fn set_operation_name(&mut self, name: impl Into<String>) {
        self.operation_name = Some(name.into());
    }

    /// The extensions sent with the operation: the prebuilt body's and the ones plugins added.
    /// Parsed on every call, keep the result if you need it more than once.
    pub fn extensions(&self) -> HashMap<String, Value> {
        let mut all: HashMap<String, Value> = self
            .body
            .as_ref()
            .and_then(|body| sonic_rs::get(body.as_slice(), &["extensions"]).ok())
            .and_then(|v| sonic_rs::from_str(v.as_raw_str()).ok())
            .unwrap_or_default();
        for (name, value) in self.extensions.iter().flatten() {
            all.insert(name.clone(), value.clone());
        }
        all
    }

    /// The request body as it was built, when it was built ahead of time (JSON)
    pub fn body(&self) -> Option<&[u8]> {
        self.body.as_deref()
    }

    /// The `operationName` and `extensions` a plugin set go into the prebuilt body, spliced in
    /// as bytes: the rest of the body (the variables) goes out as it was written. Taken out of
    /// the request after, so nothing adds them again.
    pub(crate) fn write_plugin_fields_into_body(&mut self) {
        let Some(body) = self.body.as_mut() else {
            return;
        };
        if let Some(name) = self.operation_name.take() {
            name_body(body, &name);
        }
        if let Some(extensions) = self.extensions.take().filter(|e| !e.is_empty()) {
            add_extensions(body, &extensions);
        }
    }

    pub fn add_request_extensions_field(&mut self, key: String, value: Value) {
        self.extensions
            .get_or_insert_with(HashMap::new)
            .insert(key, value);
    }
}

/// `text` with its operation called `name`: `{…}` becomes `query name {…}`, a keyword gets
/// the name after it, in place of the one it has
fn name_operation(text: &str, name: &str) -> String {
    let keyword = ["query", "mutation", "subscription"]
        .into_iter()
        .find(|k| text.starts_with(k) && !text[k.len()..].starts_with(is_name_char));
    let (keyword, rest) = match keyword {
        Some(k) => (k, text[k.len()..].trim_start()),
        None => ("query", text),
    };
    // the name it had, if any
    let rest = rest.trim_start_matches(is_name_char).trim_start();
    format!("{keyword} {name}{rest}")
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `{"query":"<text>"[,"operationName":"<name>"],…}` with its operation called `name`: the text
/// and `operationName`, the rest as it is
fn name_body(body: &mut Vec<u8>, name: &str) {
    let Some((end, text)) = body_query(body) else {
        return;
    };
    let mut rest = &body[end..];
    // a name it already has goes
    if let Some(after) = rest.strip_prefix(b",\"operationName\":\"") {
        let mut i = 0;
        while i < after.len() && after[i] != b'"' {
            i += if after[i] == b'\\' { 2 } else { 1 };
        }
        rest = after.get(i + 1..).unwrap_or_default();
    }
    let json_string = crate::executor::json_writer::json_string;
    let mut named = Vec::with_capacity(body.len() + 2 * name.len() + 32);
    named.extend_from_slice(b"{\"query\":");
    json_string(&mut named, &name_operation(&text, name));
    named.extend_from_slice(b",\"operationName\":");
    json_string(&mut named, name);
    named.extend_from_slice(rest);
    *body = named;
}

/// Where the body's top-level `extensions` value is, `start..end`: a key named `extensions`
/// inside the variables or a forwarded claim isn't it
fn extensions_span(body: &[u8]) -> Option<(usize, usize)> {
    let ext = sonic_rs::get(body, &["extensions"]).ok()?;
    let raw = ext.as_raw_str();
    let start = (raw.as_ptr() as usize).checked_sub(body.as_ptr() as usize)?;
    (start < body.len()).then_some((start, start + raw.len()))
}

/// `extensions` added to a JSON object body, replacing ones there under the same names
pub(crate) fn add_extensions(body: &mut Vec<u8>, extensions: &SubgraphRequestExtensions) {
    if extensions.is_empty() {
        return;
    }
    let Ok(object) = sonic_rs::to_vec(extensions) else {
        return;
    };
    let keys = extensions.keys().map(String::as_str);
    insert_extensions(body, keys, &[&object[1..object.len() - 1]]);
}

/// `members` (`"key":value,…`, its pieces in order) put into a JSON object body: first in its
/// top-level `extensions`, else in a new `extensions` last. Members there under one of `keys`
/// go first, so the new ones win; only then is that object parsed and written again, the rest
/// of the body stays as written.
pub(crate) fn insert_extensions<'k>(
    body: &mut Vec<u8>,
    keys: impl IntoIterator<Item = &'k str>,
    members: &[&[u8]],
) {
    let Some(close) = body.iter().rposition(|b| !b.is_ascii_whitespace()) else {
        return;
    };
    if body[close] != b'}' {
        return;
    }
    let Some((start, end)) = extensions_span(body) else {
        // a member before it, unless the body is `{}`
        let empty = body[..close].iter().rposition(|b| !b.is_ascii_whitespace());
        let open: &[u8] = match empty.map(|i| body[i]) {
            Some(b'{') => b"\"extensions\":{",
            _ => b",\"extensions\":{",
        };
        insert_at(body, close, open, members, b"}");
        return;
    };
    if body[start] != b'{' {
        body.splice(start..end, *b"{}");
        insert_at(body, start + 1, b"", members, b"");
        return;
    }
    let mut keys = keys.into_iter();
    let mut end = end;
    if let Some(first) = keys.find(|key| sonic_rs::get(&body[start..end], &[*key]).is_ok()) {
        let Ok(mut kept) = sonic_rs::from_slice::<SubgraphRequestExtensions>(&body[start..end])
        else {
            return;
        };
        kept.remove(first);
        for key in keys {
            kept.remove(key);
        }
        let Ok(object) = sonic_rs::to_vec(&kept) else {
            return;
        };
        let written = start + object.len();
        body.splice(start..end, object);
        end = written;
    }
    let comma: &[u8] = if body[start + 1..end - 1].iter().all(u8::is_ascii_whitespace) {
        b""
    } else {
        b","
    };
    insert_at(body, start + 1, b"", members, comma);
}

/// `pre`, `parts` and `post` written into `body` at `at`, what's after it moved once
fn insert_at(body: &mut Vec<u8>, at: usize, pre: &[u8], parts: &[&[u8]], post: &[u8]) {
    let len = pre.len() + post.len() + parts.iter().map(|p| p.len()).sum::<usize>();
    let old = body.len();
    body.resize(old + len, 0);
    body.copy_within(at..old, at + len);
    let mut i = at;
    let pieces = std::iter::once(pre).chain(parts.iter().copied());
    for piece in pieces.chain(std::iter::once(post)) {
        body[i..i + piece.len()].copy_from_slice(piece);
        i += piece.len();
    }
}

/// Where the query string of `{"query":"<text>",…` ends (just past its closing quote), and
/// the text
/// `variables` of a `{"query":…,"variables":{…}}` body, empty when there are none
pub(crate) fn body_variables(body: &[u8]) -> HashMap<String, Value> {
    sonic_rs::get(body, &["variables"])
        .ok()
        .and_then(|v| sonic_rs::from_str(v.as_raw_str()).ok())
        .unwrap_or_default()
}

pub(crate) fn body_query(body: &[u8]) -> Option<(usize, String)> {
    const START: usize = b"{\"query\":".len();
    if !body.starts_with(b"{\"query\":\"") {
        return None;
    }
    let mut i = START + 1;
    while i < body.len() && body[i] != b'"' {
        i += if body[i] == b'\\' { 2 } else { 1 };
    }
    let end = i + 1;
    let text = sonic_rs::from_slice(body.get(START..end)?).ok()?;
    Some((end, text))
}

#[cfg(test)]
mod variables_tests {
    use sonic_rs::JsonValueTrait;

    #[test]
    fn reads_variables_from_a_body() {
        let vars = super::body_variables(br#"{"query":"{a}","variables":{"n":1,"s":"x"}}"#);
        assert_eq!(vars["n"].as_i64(), Some(1));
        assert_eq!(vars["s"].as_str(), Some("x"));
        assert!(super::body_variables(br#"{"query":"{a}"}"#).is_empty());
    }
}

#[cfg(test)]
mod name_operation_tests {
    #[test]
    fn names_the_operation() {
        let name = |text| super::name_operation(text, "Op");
        assert_eq!(name("{a}"), "query Op{a}");
        assert_eq!(name("query{a}"), "query Op{a}");
        assert_eq!(name("query($x:Int){a(x:$x)}"), "query Op($x:Int){a(x:$x)}");
        assert_eq!(name("mutation Old__2 {a}"), "mutation Op{a}");
        assert_eq!(name("subscription Old{a}"), "subscription Op{a}");
    }
}

#[cfg(test)]
mod plugin_fields_tests {
    use super::*;
    use sonic_rs::JsonValueTrait;

    fn ext(key: &str, value: &str) -> SubgraphRequestExtensions {
        HashMap::from([(key.to_string(), Value::from(value))])
    }

    fn named(body: &str, name: &str) -> String {
        let mut b = body.as_bytes().to_vec();
        name_body(&mut b, name);
        String::from_utf8(b).unwrap()
    }

    fn extended(body: &str, key: &str, value: &str) -> String {
        let mut b = body.as_bytes().to_vec();
        add_extensions(&mut b, &ext(key, value));
        String::from_utf8(b).unwrap()
    }

    #[test]
    fn names_the_body_and_keeps_the_rest_as_written() {
        let vars = r#""variables":{"n":123456789012345678901234567890,"f":1.50}"#;
        assert_eq!(
            named(&format!(r#"{{"query":"{{a}}",{vars}}}"#), "P"),
            format!(r#"{{"query":"query P{{a}}","operationName":"P",{vars}}}"#)
        );
        // a name it had is replaced, in the text too
        assert_eq!(
            named(
                &format!(r#"{{"query":"query Old($x:Int){{a}}","operationName":"Old",{vars}}}"#),
                "P"
            ),
            format!(r#"{{"query":"query P($x:Int){{a}}","operationName":"P",{vars}}}"#)
        );
    }

    #[test]
    fn extensions_go_last_or_into_the_ones_there() {
        assert_eq!(
            extended(r#"{"query":"{a}","variables":{"n":1.50}}"#, "t", "x"),
            r#"{"query":"{a}","variables":{"n":1.50},"extensions":{"t":"x"}}"#
        );
        let merged = extended(
            r#"{"query":"{a}","variables":{},"extensions":{"code":"C"}}"#,
            "t",
            "x",
        );
        let value: sonic_rs::Value = sonic_rs::from_str(&merged).unwrap();
        assert_eq!(value["extensions"]["code"].as_str(), Some("C"), "{merged}");
        assert_eq!(value["extensions"]["t"].as_str(), Some("x"), "{merged}");
        assert!(merged.starts_with(r#"{"query":"{a}","variables":{},"extensions":{"#));
        assert_eq!(extended("{}", "t", "x"), r#"{"extensions":{"t":"x"}}"#);
    }

    #[test]
    fn extensions_go_into_bodies_with_whitespace() {
        assert_eq!(
            extended(r#"{"extensions":null}"#, "t", "x"),
            r#"{"extensions":{"t":"x"}}"#
        );
        assert_eq!(extended("{ }", "t", "x"), r#"{ "extensions":{"t":"x"}}"#);
        assert_eq!(
            extended("{\"query\":\"{a}\"} \n", "t", "x"),
            "{\"query\":\"{a}\",\"extensions\":{\"t\":\"x\"}} \n"
        );
        assert_eq!(
            extended(r#"{"query":"{a}","extensions":{ }}"#, "t", "x"),
            r#"{"query":"{a}","extensions":{"t":"x" }}"#
        );
        assert_eq!(
            extended(r#"{"query":"{a}","extensions": { "c" : 1.50 } }"#, "t", "x"),
            r#"{"query":"{a}","extensions": {"t":"x", "c" : 1.50 } }"#
        );
        // not an object: left as it is
        assert_eq!(extended("[]", "t", "x"), "[]");
    }

    // a member under the same name is replaced, the others are kept
    #[test]
    fn an_extension_with_the_same_name_is_replaced() {
        let merged = extended(
            r#"{"query":"{a}","extensions":{"t":"old","c":"C"}}"#,
            "t",
            "x",
        );
        let value: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(value["extensions"]["t"], "x", "{merged}");
        assert_eq!(value["extensions"]["c"], "C", "{merged}");
        assert_eq!(merged.matches("\"t\"").count(), 1, "{merged}");
    }

    #[test]
    fn an_extensions_key_inside_the_variables_is_left_alone() {
        let body = r#"{"query":"{a}","variables":{"input":{"a":1,"extensions":{"k":1}}}}"#;
        assert_eq!(
            extended(body, "t", "x"),
            r#"{"query":"{a}","variables":{"input":{"a":1,"extensions":{"k":1}}},"extensions":{"t":"x"}}"#
        );
    }

    // a forwarded claim named `extensions` isn't the body's: the members merge into the
    // top-level one, which stays the only one
    #[test]
    fn an_extensions_key_inside_a_claim_is_left_alone() {
        let body = r#"{"query":"{a}","variables":{},"extensions":{"jwt":{"sub":"7","extensions":{"team":"A"}}}}"#;
        let merged = extended(body, "t", "x");
        let value: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(
            value["extensions"]["jwt"]["extensions"]["team"], "A",
            "{merged}"
        );
        assert_eq!(value["extensions"]["t"], "x", "{merged}");
        assert_eq!(merged.matches("\"extensions\":").count(), 2, "{merged}");
    }
}
