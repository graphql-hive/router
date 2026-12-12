use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
    time::Duration,
};

use aws_lc_rs::digest;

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
    pub custom_scalar_paths: Option<&'a CustomScalarPaths>,
    /// The fields the response has, to read it faster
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

    /// The `operationName` and `extensions` a plugin set go into the prebuilt body. A prebuilt
    /// body leaves both empty, so anything there is a plugin's.
    pub(crate) fn write_plugin_fields_into_body(&mut self) {
        use sonic_rs::{JsonValueMutTrait, JsonValueTrait};
        let set = self.operation_name.is_some() || self.extensions.is_some();
        let Some(body) = self.body.as_mut().filter(|_| set) else {
            return;
        };
        let Ok(mut object) = sonic_rs::from_slice::<sonic_rs::Object>(body) else {
            return;
        };
        if let Some(name) = &self.operation_name {
            object.insert("operationName", Value::from(name.as_str()));
            // the text's operation takes the name too, or the subgraph can't find it
            let named = object
                .get(&"query")
                .and_then(|q| q.as_str())
                .map(|text| name_operation(text, name));
            if let Some(named) = named {
                object.insert("query", Value::from(named.as_str()));
            }
        }
        let mut merge = |key: &str, entries: Vec<(String, Value)>| {
            if !matches!(object.get(&key), Some(v) if v.is_object()) {
                object.insert(key, sonic_rs::Object::new());
            }
            let Some(map) = object.get_mut(&key).and_then(|v| v.as_object_mut()) else {
                return;
            };
            for (name, value) in entries {
                map.insert(&name, value);
            }
        };
        if let Some(extensions) = &self.extensions {
            let entries = extensions
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect();
            merge("extensions", entries);
        }
        if let Ok(rebuilt) = sonic_rs::to_vec(&object) {
            *body = rebuilt;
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
