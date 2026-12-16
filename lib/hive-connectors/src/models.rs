use std::collections::HashSet;

use http::HeaderName;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;

use crate::{
    mapping::{ParseError, Selection, StringTemplate, UrlKind},
    ConnectVersion,
};

/// A problem compiling a connector directive, independent of its location in a schema.
/// Subgraph validation also supplies the affected declaration.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
#[non_exhaustive]
pub struct Diagnostic {
    /// An Apollo Connectors validation code, with `GRAPHQL_ERROR` for malformed arguments
    /// and the runtime-only Hive extension `INVALID_BATCH` for a nonpositive `batch.maxSize`.
    /// Hive uses `GRAPHQL_ERROR` for the code Rover prints as `GRAPH_QL_ERROR`.
    ///
    /// The following codes are grouped by the part of the declaration they describe:
    ///
    /// - Sources and links: `EMPTY_SOURCE_NAME`, `INVALID_SOURCE_NAME`, `DUPLICATE_SOURCE_NAME`,
    ///   `NO_SOURCES_DEFINED`, `SOURCE_NAME_MISMATCH`, `NO_SOURCE_IMPORT` (warning).
    /// - Requests: `HTTP_OMITTED_REQUIRES_V0_4`, `MISSING_HTTP_METHOD`, `MULTIPLE_HTTP_METHODS`,
    ///   `ABSOLUTE_CONNECT_URL_WITH_SOURCE`, `RELATIVE_CONNECT_URL_WITHOUT_SOURCE`, `INVALID_URL`,
    ///   `INVALID_URL_SCHEME`, `INVALID_URL_PROPERTY`, `INVALID_HEADER`, `HTTP_HEADER_NAME_COLLISION`,
    ///   `INVALID_BODY`, `REQUESTLESS_SELECTION_USES_REQUEST_DATA`.
    /// - Mappings: `INVALID_SELECTION`, `INVALID_ERRORS_MESSAGE`, `INVALID_IS_SUCCESS`,
    ///   `UNDEFINED_ARGUMENT`, `UNDEFINED_FIELD`, `UNSUPPORTED_VARIABLE_TYPE`, `CIRCULAR_REFERENCE`,
    ///   `SELECTED_FIELD_NOT_FOUND`, `GROUP_SELECTION_IS_NOT_OBJECT`, `GROUP_SELECTION_REQUIRED_FOR_OBJECT`.
    /// - Entities: `CONNECT_BATCH_AND_THIS`, `CONNECT_ON_TYPE_MUST_BE_ENTITY`, `ENTITY_NOT_ON_ROOT_QUERY`,
    ///   `ENTITY_RESOLVER_ARGUMENT_MISMATCH`, `ENTITY_TYPE_INVALID`, `MISSING_ENTITY_CONNECTOR`,
    ///   `CONNECTORS_CANNOT_RESOLVE_KEY`, `CONNECTORS_BATCH_KEY_NOT_IN_SELECTION`, `CONNECTORS_NON_ROOT_BATCH_KEY`.
    /// - Schema: `CONNECT_ON_ROOT`, `INVALID_CONNECTOR_ID_NAME`, `DUPLICATE_ID_NAME`, `MISSING_SCHEMA_TYPE`,
    ///   `SUBSCRIPTION_IN_CONNECTORS`, `CONNECTORS_UNRESOLVED_FIELD`, `CONNECTORS_FIELD_WITH_ARGUMENTS`,
    ///   `CONNECTORS_UNSUPPORTED_ABSTRACT_TYPE`, `CONNECTORS_UNSUPPORTED_FEDERATION_DIRECTIVE`.
    pub code: &'static str,
    /// The directive argument path, such as `http.headers[0].value`, when known.
    pub argument: Option<String>,
    /// A human-readable explanation. Use `argument` and `location` for structured context.
    pub message: String,
    /// The zero-based byte offset in the decoded argument string, when known.
    pub offset: Option<usize>,
    /// The affected declaration, available during subgraph validation.
    pub location: Option<Box<crate::validation::Location>>,
}

impl Diagnostic {
    pub(crate) fn new(code: &'static str, argument: &str, message: impl Into<String>) -> Self {
        Self {
            code,
            location: None,
            argument: (!argument.is_empty()).then(|| argument.to_owned()),
            message: message.into(),
            offset: None,
        }
    }

    fn parse(code: &'static str, argument: &str, error: ParseError) -> Self {
        Self {
            code,
            argument: Some(argument.to_owned()),
            message: format!("{argument}: {error}"),
            offset: Some(error.offset),
            location: None,
        }
    }
}

/// The type or field on which a subgraph declares `@connect`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectorPosition {
    /// The declaring type or the parent type of the declaring field.
    pub type_name: String,
    /// The field name, or `None` for a type-level connector.
    pub field_name: Option<String>,
}

/// A compiled `@connect` directive.
#[derive(Debug)]
pub struct Connector {
    /// Where the directive was applied.
    pub position: ConnectorPosition,
    /// The explicit connector identifier, if supplied.
    pub id: Option<String>,
    /// The name of the referenced `@source`, if any.
    pub source: Option<String>,
    /// Maps a successful response to the GraphQL result.
    pub selection: Selection,
    /// Whether the connector is explicitly marked as an entity resolver.
    pub entity: bool,
    /// The outbound request, absent for requestless connectors.
    pub http: Option<ConnectHttp>,
    /// Options for combining multiple inputs into a request.
    pub batch: Option<Batch>,
    /// Mappings for unsuccessful responses.
    pub errors: Option<Errors>,
    /// Determines whether a response is successful.
    pub is_success: Option<Selection>,
}

impl Connector {
    /// Compiles the JSON object of `@connect` arguments without resolving schema references.
    pub fn compile(
        version: ConnectVersion,
        position: ConnectorPosition,
        arguments: Value,
    ) -> Result<Self, Diagnostic> {
        Self::compile_with(version, position, arguments, |_| true)
    }

    /// Applies Hive Router's additional header restrictions and resolves source names before parsing mappings.
    /// The callback must return true for names declared by `@source` in this subgraph, including for requestless connectors.
    pub fn compile_with(
        version: ConnectVersion,
        position: ConnectorPosition,
        arguments: Value,
        source_exists: impl FnOnce(&str) -> bool,
    ) -> Result<Self, Diagnostic> {
        if let Some(id) = arguments.get("id") {
            crate::validation::check_connector_id(id.as_str().unwrap_or_default())?;
        }
        let args: ConnectArguments = decode_args(arguments)?;
        let http = args.http.map(ConnectHttpArguments::validate).transpose()?;
        if http.is_none() && version != ConnectVersion::V0_4 {
            return Err(Diagnostic::new(
                "HTTP_OMITTED_REQUIRES_V0_4",
                "http",
                "http is required before connect v0.4",
            ));
        }
        if let Some(source) = args.source.as_deref() {
            if !source_exists(source) {
                return Err(Diagnostic::new(
                    "SOURCE_NAME_MISMATCH",
                    "source",
                    format!("unknown source {source}"),
                ));
            }
        }
        if args
            .batch
            .as_ref()
            .and_then(|batch| batch.max_size)
            .is_some_and(|size| size <= 0)
        {
            return Err(Diagnostic::new(
                "INVALID_BATCH",
                "batch.maxSize",
                "batch.maxSize must be positive",
            ));
        }
        let has_source = args.source.is_some();
        Ok(Self {
            position,
            id: args.id,
            source: args.source,
            selection: parse_selection(version, "selection", &args.selection)?,
            entity: args.entity.unwrap_or_default(),
            http: http
                .map(|http| http.compile(version, has_source, false))
                .transpose()?,
            batch: args.batch,
            errors: compile_errors(version, args.errors)?,
            is_success: parse_optional_selection(version, "isSuccess", args.is_success)?,
        })
    }

    pub(crate) fn compile_for_validation(
        version: ConnectVersion,
        position: ConnectorPosition,
        arguments: Value,
        source_error: Option<Diagnostic>,
    ) -> Result<Self, Vec<Diagnostic>> {
        if arguments.get("http").is_none() && version != ConnectVersion::V0_4 {
            return Err(vec![Diagnostic::new(
                "HTTP_OMITTED_REQUIRES_V0_4",
                "http",
                "http is required before connect v0.4",
            )]);
        }
        let mut diagnostics = explicit_nulls(&arguments);
        let mut methods = ["GET", "POST", "PUT", "PATCH", "DELETE"]
            .into_iter()
            .filter_map(|name| arguments["http"].get(name));
        let null_method = methods.next().is_some_and(Value::is_null);
        let multiple_methods = methods.next().is_some();
        let args: ConnectArguments = decode_args(arguments).map_err(|err| vec![err])?;
        let selection = collect_error(
            &mut diagnostics,
            parse_selection(version, "selection", &args.selection).and_then(|s| {
                if s.is_empty() {
                    Err(Diagnostic::new(
                        "INVALID_SELECTION",
                        "selection",
                        "a mapping is required",
                    ))
                } else {
                    Ok(s)
                }
            }),
        );
        let mut http = None;
        if let Some(error) = source_error {
            diagnostics.push(error);
        } else if let Some(mut raw) = args.http {
            let body = collect_error(
                &mut diagnostics,
                parse_optional_selection(version, "http.body", raw.body.take()),
            );
            let headers = collect_error(
                &mut diagnostics,
                validate_headers(std::mem::take(&mut raw.headers), false)
                    .and_then(|h| compile_headers(version, h)),
            );
            let request = if multiple_methods {
                Err(Diagnostic::new(
                    "MULTIPLE_HTTP_METHODS",
                    "http",
                    "expected exactly one HTTP method",
                ))
            } else if null_method {
                Err(Diagnostic::new(
                    "GRAPHQL_ERROR",
                    "http",
                    "expected a URL string",
                ))
            } else {
                raw.validate()
                    .and_then(|request| request.compile(version, args.source.is_some(), true))
            };
            http = collect_error(&mut diagnostics, request);
            if let Some(request) = &mut http {
                request.body = body.flatten();
                request.headers = headers.unwrap_or_default();
            }
        }
        let errors = collect_error(&mut diagnostics, compile_errors(version, args.errors));
        let is_success = collect_error(
            &mut diagnostics,
            parse_optional_selection(version, "isSuccess", args.is_success),
        );
        if !diagnostics.is_empty() {
            return Err(diagnostics);
        }
        Ok(Self {
            position,
            id: args.id,
            source: args.source,
            selection: selection.unwrap(),
            entity: args.entity.unwrap_or_default(),
            http,
            batch: args.batch,
            errors: errors.flatten(),
            is_success: is_success.flatten(),
        })
    }

    /// Yields the last declaration of each header, preferring connector headers over source headers.
    pub fn effective_headers<'a>(
        &'a self,
        source: Option<&'a SourceHttp>,
    ) -> impl Iterator<Item = &'a Header> {
        let mut seen = HashSet::new();
        self.http
            .iter()
            .flat_map(move |http| {
                http.headers.iter().rev().chain(
                    source
                        .into_iter()
                        .flat_map(|source| source.headers.iter().rev()),
                )
            })
            .filter(move |header| seen.insert(&header.name))
    }

    /// Iterates over the mappings this connector evaluates to build its request and to map a
    /// successful response: the selection, the URL, path, query, body and header templates, and
    /// the same parts of the given source. The response checks (`isSuccess` and `errors`) are not
    /// included, because entity keys must not depend on them.
    pub fn request_selections<'a>(
        &'a self,
        source: Option<&'a SourceHttp>,
        base_url: bool,
    ) -> impl Iterator<Item = &'a Selection> {
        let connect = self.http.iter().flat_map(|http| {
            http.url
                .expressions()
                .chain(&http.path)
                .chain(&http.query_params)
                .chain(&http.body)
        });
        let source_parts = source.into_iter().flat_map(move |source| {
            source.path.iter().chain(&source.query_params).chain(
                base_url
                    .then(|| source.base_url.expressions())
                    .into_iter()
                    .flatten(),
            )
        });
        let headers = self
            .effective_headers(source)
            .filter_map(|header| match &header.value {
                HeaderValue::Value(template) => Some(template.expressions()),
                HeaderValue::From(_) => None,
            })
            .flatten();
        std::iter::once(&self.selection)
            .chain(connect)
            .chain(source_parts)
            .chain(headers)
    }

    /// Returns the request and response namespaces whose headers are read without naming a header.
    pub fn unnamed_header_namespaces(
        &self,
        source: Option<&Source>,
        base_url: bool,
    ) -> HashSet<&'static str> {
        let source = source.filter(|_| self.http.is_some());
        let errors = source
            .and_then(|source| source.errors.as_ref())
            .into_iter()
            .chain(self.errors.as_ref())
            .flat_map(|errors| errors.message.iter().chain(&errors.extensions));
        self.request_selections(source.map(|source| &source.http), base_url)
            .chain(
                self.is_success
                    .as_ref()
                    .or_else(|| source?.is_success.as_ref()),
            )
            .chain(errors)
            .flat_map(Selection::variable_paths)
            .filter_map(|path| path.unnamed_header_namespace())
            .collect()
    }
}

/// A compiled `@source` directive shared by connectors in one subgraph.
#[derive(Debug)]
pub struct Source {
    /// The name used by `@connect(source:)`.
    pub name: String,
    /// Request settings shared by connectors using this source.
    pub http: SourceHttp,
    /// Default mappings for unsuccessful responses.
    pub errors: Option<Errors>,
    /// The default condition for treating a response as successful.
    pub is_success: Option<Selection>,
}

/// HTTP request defaults from `@source`.
#[derive(Debug)]
pub struct SourceHttp {
    /// The base URL against which connector URLs are resolved.
    pub base_url: StringTemplate,
    /// Computes additional path segments.
    pub path: Option<Selection>,
    /// Computes additional query parameters.
    pub query_params: Option<Selection>,
    /// Default request headers in declaration order.
    pub headers: Vec<Header>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SourceArguments {
    name: String,
    #[serde(deserialize_with = "deserialize_object")]
    http: SourceHttpArguments,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    errors: Option<ErrorsArguments>,
    is_success: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SourceHttpArguments {
    #[serde(rename = "baseURL")]
    base_url: String,
    path: Option<String>,
    query_params: Option<String>,
    #[serde(default, deserialize_with = "deserialize_headers")]
    headers: Vec<HeaderArguments>,
}

/// The HTTP methods supported by `@connect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectorHttpMethod {
    /// HTTP GET.
    Get,
    /// HTTP POST.
    Post,
    /// HTTP PUT.
    Put,
    /// HTTP PATCH.
    Patch,
    /// HTTP DELETE.
    Delete,
}

impl From<ConnectorHttpMethod> for http::Method {
    fn from(method: ConnectorHttpMethod) -> Self {
        match method {
            ConnectorHttpMethod::Get => Self::GET,
            ConnectorHttpMethod::Post => Self::POST,
            ConnectorHttpMethod::Put => Self::PUT,
            ConnectorHttpMethod::Patch => Self::PATCH,
            ConnectorHttpMethod::Delete => Self::DELETE,
        }
    }
}

/// An HTTP request declared by `@connect`.
#[derive(Debug)]
pub struct ConnectHttp {
    /// The method selected by the URL argument.
    pub method: ConnectorHttpMethod,
    /// The relative or absolute request URL.
    pub url: StringTemplate,
    /// Computes additional path segments.
    pub path: Option<Selection>,
    /// Computes additional query parameters.
    pub query_params: Option<Selection>,
    /// Computes the request body.
    pub body: Option<Selection>,
    /// Request headers in declaration order.
    pub headers: Vec<Header>,
}

struct RawConnectHttp {
    method: ConnectorHttpMethod,
    url: String,
    path: Option<String>,
    query_params: Option<String>,
    body: Option<String>,
    headers: Vec<RawHeader>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConnectHttpArguments {
    #[serde(rename = "GET")]
    get: Option<String>,
    #[serde(rename = "POST")]
    post: Option<String>,
    #[serde(rename = "PUT")]
    put: Option<String>,
    #[serde(rename = "PATCH")]
    patch: Option<String>,
    #[serde(rename = "DELETE")]
    delete: Option<String>,
    path: Option<String>,
    query_params: Option<String>,
    body: Option<String>,
    #[serde(default, deserialize_with = "deserialize_headers")]
    headers: Vec<HeaderArguments>,
}

/// A request header declared by a connector or source.
#[derive(Clone, Debug)]
pub struct Header {
    /// The outbound header name.
    pub name: HeaderName,
    /// How the header value is obtained.
    pub value: HeaderValue,
}

/// The two mutually exclusive ways to supply a connector header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeaderValue {
    /// Copies the named incoming header.
    From(HeaderName),
    /// Renders a value template.
    Value(StringTemplate),
}

struct RawHeader {
    name: HeaderName,
    value: RawHeaderValue,
}

enum RawHeaderValue {
    From(HeaderName),
    Value(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderArguments {
    name: String,
    from: Option<String>,
    value: Option<String>,
}

/// Headers excluded from forwarding by Hive Router, including HTTP hop-by-hop headers.
pub const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "proxy-connection",
    "host",
    "content-length",
    // The router decompresses client request bodies before subgraph fetches (and, symmetrically,
    // would decompress subgraph responses before returning them to the client). Forwarding the
    // original `content-encoding` would describe a body that no longer matches it, causing the
    // receiving side to fail decompressing already-plaintext bytes.
    "content-encoding",
];

/// Returns true for headers that the HTTP client manages itself, so connector declarations
/// may not set them.
pub fn is_transport_header(name: &HeaderName) -> bool {
    // connectors may still override host
    *name == http::header::ACCEPT_ENCODING
        || (*name != http::header::HOST && HOP_BY_HOP_HEADERS.contains(&name.as_str()))
}

/// Returns whether a connector must supply `value` instead of forwarding a header with `from`.
pub fn is_static_header(name: &HeaderName) -> bool {
    matches!(name.as_str(), "content-type" | "accept" | "host")
}

fn deserialize_headers<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<HeaderArguments>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(Vec::new());
    }
    match value {
        Value::Array(headers) => headers.into_iter().map(decode_object).collect(),
        value => decode_object(value).map(|header| vec![header]),
    }
}

fn decode_object<T: DeserializeOwned, E: serde::de::Error>(value: Value) -> Result<T, E> {
    if !value.is_object() {
        return Err(E::custom("expected an object"));
    }
    serde_json::from_value(value).map_err(E::custom)
}

fn deserialize_object<'de, T: DeserializeOwned, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    decode_object(Value::deserialize(deserializer)?)
}

fn deserialize_optional_object<'de, T: DeserializeOwned, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::<Value>::deserialize(deserializer)?
        .map(decode_object)
        .transpose()
}

/// Batching options for a connector request.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Batch {
    /// The maximum number of inputs per request, if specified.
    pub max_size: Option<i32>,
}

/// Mappings from an unsuccessful response to a GraphQL error.
#[derive(Debug)]
pub struct Errors {
    /// Computes the error message.
    pub message: Option<Selection>,
    /// Computes the error extensions object.
    pub extensions: Option<Selection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorsArguments {
    message: Option<String>,
    extensions: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConnectArguments {
    // accepted and type-checked, unused by the router at runtime
    id: Option<String>,
    source: Option<String>,
    selection: String,
    entity: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    http: Option<ConnectHttpArguments>,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    batch: Option<Batch>,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    errors: Option<ErrorsArguments>,
    is_success: Option<String>,
}

fn collect_error<T>(diagnostics: &mut Vec<Diagnostic>, result: Result<T, Diagnostic>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            diagnostics.push(error);
            None
        }
    }
}

// optional fields lose the distinction between null and omitted during deserialization
fn explicit_nulls(args: &Value) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for (parent, prefix, keys) in [
        (args, "", &["http", "errors", "isSuccess"][..]),
        (&args["http"], "http.", &["body", "path", "queryParams"]),
        (&args["errors"], "errors.", &["message", "extensions"]),
    ] {
        for key in keys {
            if parent.get(*key).is_some_and(Value::is_null) {
                diagnostics.push(Diagnostic::new(
                    "GRAPHQL_ERROR",
                    &format!("{prefix}{key}"),
                    "expected a non-null argument",
                ));
            }
        }
    }
    if let Some(headers) = args["http"].get("headers") {
        if headers.is_null() {
            diagnostics.push(Diagnostic::new(
                "INVALID_HEADER",
                "http.headers",
                "expected header declarations",
            ));
        } else {
            for (index, header) in headers
                .as_array()
                .map_or(std::slice::from_ref(headers), Vec::as_slice)
                .iter()
                .enumerate()
            {
                if header.get("from").is_some()
                    && header.get("value").is_some()
                    && (header["from"].is_null() || header["value"].is_null())
                {
                    diagnostics.push(Diagnostic::new(
                        "INVALID_HEADER",
                        &format!("http.headers[{index}]"),
                        "specify only one of from or value",
                    ));
                }
            }
        }
    }
    diagnostics
}

impl Source {
    pub(crate) fn compile_for_validation(
        version: ConnectVersion,
        arguments: Value,
    ) -> Result<Self, Vec<Diagnostic>> {
        let mut diagnostics = explicit_nulls(&arguments);
        let args: SourceArguments = decode_args(arguments).map_err(|err| vec![err])?;
        let base_url = collect_error(
            &mut diagnostics,
            StringTemplate::parse(&args.http.base_url, version)
                .map_err(|err| Diagnostic::parse("INVALID_URL", "http.baseURL", err)),
        );
        let path = collect_error(
            &mut diagnostics,
            parse_optional_selection(version, "http.path", args.http.path),
        );
        let query_params = collect_error(
            &mut diagnostics,
            parse_optional_selection(version, "http.queryParams", args.http.query_params),
        );
        let headers = collect_error(
            &mut diagnostics,
            validate_headers(args.http.headers, false).and_then(|h| compile_headers(version, h)),
        );
        let errors = collect_error(&mut diagnostics, compile_errors(version, args.errors));
        let is_success = collect_error(
            &mut diagnostics,
            parse_optional_selection(version, "isSuccess", args.is_success),
        );
        if !diagnostics.is_empty() {
            return Err(diagnostics);
        }
        Ok(Self {
            name: args.name,
            http: SourceHttp {
                base_url: base_url.unwrap(),
                path: path.flatten(),
                query_params: query_params.flatten(),
                headers: headers.unwrap(),
            },
            errors: errors.flatten(),
            is_success: is_success.flatten(),
        })
    }

    /// Compiles the JSON object of `@source` arguments for a subgraph's Connect version.
    /// Applies Hive Router's additional header restrictions before parsing source templates.
    pub fn compile(version: ConnectVersion, arguments: Value) -> Result<Self, Diagnostic> {
        let args: SourceArguments = decode_args(arguments)?;
        let headers = validate_headers(args.http.headers, true)?;
        Ok(Source {
            name: args.name,
            http: SourceHttp {
                base_url: parse_url(
                    version,
                    "http.baseURL",
                    &args.http.base_url,
                    UrlKind::Source,
                )?,
                path: parse_optional_selection(version, "http.path", args.http.path)?,
                query_params: parse_optional_selection(
                    version,
                    "http.queryParams",
                    args.http.query_params,
                )?,
                headers: compile_headers(version, headers)?,
            },
            errors: compile_errors(version, args.errors)?,
            is_success: parse_optional_selection(version, "isSuccess", args.is_success)?,
        })
    }
}

impl ConnectHttpArguments {
    fn validate(self) -> Result<RawConnectHttp, Diagnostic> {
        use ConnectorHttpMethod::*;
        let headers = validate_headers(self.headers, true)?;
        let mut methods = [
            (Get, self.get),
            (Post, self.post),
            (Put, self.put),
            (Patch, self.patch),
            (Delete, self.delete),
        ]
        .into_iter()
        .filter_map(|(method, url)| Some((method, url?)));
        let reason = "http requires exactly one HTTP method";
        let (method, url) = methods
            .next()
            .ok_or_else(|| Diagnostic::new("MISSING_HTTP_METHOD", "http", reason))?;
        if methods.next().is_some() {
            return Err(Diagnostic::new("MULTIPLE_HTTP_METHODS", "http", reason));
        }
        Ok(RawConnectHttp {
            method,
            url,
            path: self.path,
            query_params: self.query_params,
            body: self.body,
            headers,
        })
    }
}

impl RawConnectHttp {
    fn compile(
        self,
        version: ConnectVersion,
        has_source: bool,
        composition: bool,
    ) -> Result<ConnectHttp, Diagnostic> {
        let argument = format!("http.{}", http::Method::from(self.method));
        let kind = if has_source {
            UrlKind::SourcedConnect
        } else {
            UrlKind::SourcelessConnect
        };
        Ok(ConnectHttp {
            method: self.method,
            url: if composition {
                let url = StringTemplate::parse(&self.url, version)
                    .map_err(|error| Diagnostic::parse("INVALID_URL", &argument, error))?;
                url.validate_composition_url(kind)
                    .map_err(|(code, reason)| Diagnostic::new(code, &argument, reason))?;
                url
            } else {
                parse_url(version, &argument, &self.url, kind)?
            },
            path: parse_optional_selection(version, "http.path", self.path)?,
            query_params: parse_optional_selection(version, "http.queryParams", self.query_params)?,
            body: parse_optional_selection(version, "http.body", self.body)?,
            headers: compile_headers(version, self.headers)?,
        })
    }
}

fn compile_errors(
    version: ConnectVersion,
    errors: Option<ErrorsArguments>,
) -> Result<Option<Errors>, Diagnostic> {
    errors
        .map(|errors| {
            Ok(Errors {
                message: parse_optional_selection(version, "errors.message", errors.message)?,
                extensions: parse_optional_selection(
                    version,
                    "errors.extensions",
                    errors.extensions,
                )?,
            })
        })
        .transpose()
}

fn validate_headers(
    headers: Vec<HeaderArguments>,
    runtime: bool,
) -> Result<Vec<RawHeader>, Diagnostic> {
    headers
        .into_iter()
        .enumerate()
        .map(|(index, header)| {
            let invalid = |field: &str, reason| {
                Diagnostic::new(
                    "INVALID_HEADER",
                    &format!("http.headers[{index}]{field}"),
                    reason,
                )
            };
            let name = HeaderName::try_from(header.name)
                .map_err(|_| invalid(".name", "invalid header name"))?;
            if is_transport_header(&name) && (runtime || name != "proxy-connection") {
                return Err(invalid(
                    ".name",
                    "header is reserved for the HTTP transport",
                ));
            }
            let value = match (header.from, header.value) {
                (Some(from), None) => {
                    if is_static_header(&name) {
                        return Err(invalid(".from", "header does not support from"));
                    }
                    RawHeaderValue::From(
                        HeaderName::try_from(from)
                            .map_err(|_| invalid(".from", "invalid from header name"))?,
                    )
                }
                (None, Some(value)) => RawHeaderValue::Value(value),
                _ => return Err(invalid("", "header requires exactly one of from or value")),
            };
            Ok(RawHeader { name, value })
        })
        .collect()
}

fn compile_headers(
    version: ConnectVersion,
    headers: Vec<RawHeader>,
) -> Result<Vec<Header>, Diagnostic> {
    headers
        .into_iter()
        .enumerate()
        .map(|(index, header)| {
            let value = match header.value {
                RawHeaderValue::From(name) => HeaderValue::From(name),
                RawHeaderValue::Value(value) => {
                    HeaderValue::Value(StringTemplate::parse(&value, version).map_err(|error| {
                        Diagnostic::parse(
                            "INVALID_HEADER",
                            &format!("http.headers[{index}].value"),
                            error,
                        )
                    })?)
                }
            };
            Ok(Header {
                name: header.name,
                value,
            })
        })
        .collect()
}

fn parse_selection(
    version: ConnectVersion,
    argument: &str,
    value: &str,
) -> Result<Selection, Diagnostic> {
    Selection::parse(value, version).map_err(|error| {
        let code = match argument {
            "http.body" => "INVALID_BODY",
            "http.path" | "http.queryParams" => "INVALID_URL_PROPERTY",
            "errors.message" | "errors.extensions" => "INVALID_ERRORS_MESSAGE",
            "isSuccess" => "INVALID_IS_SUCCESS",
            _ => "INVALID_SELECTION",
        };
        Diagnostic::parse(code, argument, error)
    })
}

fn parse_optional_selection(
    version: ConnectVersion,
    argument: &str,
    value: Option<String>,
) -> Result<Option<Selection>, Diagnostic> {
    value
        .as_deref()
        .map(|value| parse_selection(version, argument, value))
        .transpose()
}

fn parse_url(
    version: ConnectVersion,
    argument: &str,
    value: &str,
    kind: UrlKind,
) -> Result<StringTemplate, Diagnostic> {
    let url = StringTemplate::parse(value, version)
        .map_err(|error| Diagnostic::parse("INVALID_URL", argument, error))?;
    url.validate_url(kind)
        .map_err(|error| Diagnostic::new(error.code, argument, format!("{argument}: {error}")))?;
    Ok(url)
}

fn decode_args<T: DeserializeOwned>(args: Value) -> Result<T, Diagnostic> {
    if !args.is_object() {
        return Err(Diagnostic {
            code: "GRAPHQL_ERROR",
            argument: None,
            location: None,
            message: "args must be an object".into(),
            offset: None,
        });
    }
    serde_json::from_value(args).map_err(|error| {
        let error = error.to_string();
        // type, value and variant errors quote the offending value, keep only what was expected
        let message = match error.rsplit_once(", expected ") {
            Some((found, expected)) if !found.starts_with("unknown field") => {
                format!("invalid value, expected {expected}")
            }
            _ => error,
        };
        Diagnostic {
            code: "GRAPHQL_ERROR",
            argument: None,
            message,
            location: None,
            offset: None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compiles_connector_arguments_and_reports_mapping_offsets() {
        let compile = |args| {
            Connector::compile(
                ConnectVersion::V0_4,
                ConnectorPosition {
                    type_name: "Query".into(),
                    field_name: Some("item".into()),
                },
                args,
            )
        };
        let connector = compile(json!({"id": "itemById", "selection": "$"})).unwrap();
        assert_eq!(connector.id.as_deref(), Some("itemById"));

        let error = compile(json!({"selection": "{"})).unwrap_err();
        assert_eq!(error.code, "INVALID_SELECTION");
        assert_eq!(error.argument.as_deref(), Some("selection"));
        assert!(error.offset.is_some());
        let error = compile(json!({"selection": "$", "http": {"GET": "/é/{"}})).unwrap_err();
        assert_eq!(error.code, "INVALID_URL");
        assert_eq!(error.argument.as_deref(), Some("http.GET"));
        assert_eq!(error.offset, Some("/é/".len()));
        assert_eq!(
            error.message,
            "http.GET: unterminated template expression at byte 4"
        );
    }

    #[test]
    fn compilation_diagnostics_identify_the_argument() {
        for (mut args, code, argument) in [
            (json!({}), "HTTP_OMITTED_REQUIRES_V0_4", "http"),
            (json!({"http": {}}), "MISSING_HTTP_METHOD", "http"),
            (
                json!({"http": {"headers":{"name":"connection","value":"close"}}}),
                "INVALID_HEADER",
                "http.headers[0].name",
            ),
            (
                json!({"http": {"GET": "/", "POST": "/"}}),
                "MULTIPLE_HTTP_METHODS",
                "http",
            ),
            (
                json!({"http": {"GET": "ftp://example.com"}, "source": null}),
                "INVALID_URL_SCHEME",
                "http.GET",
            ),
            (
                json!({"http": {"GET": "/"}, "source": null}),
                "RELATIVE_CONNECT_URL_WITHOUT_SOURCE",
                "http.GET",
            ),
            (
                json!({"http": {"GET": "https://example.com"}}),
                "ABSOLUTE_CONNECT_URL_WITH_SOURCE",
                "http.GET",
            ),
            (json!({"http": {"GET": "/.."}}), "INVALID_URL", "http.GET"),
            (
                json!({"http": {"GET": "/", "path": "{"}}),
                "INVALID_URL_PROPERTY",
                "http.path",
            ),
            (
                json!({"http": {"GET": "/", "queryParams": "{"}}),
                "INVALID_URL_PROPERTY",
                "http.queryParams",
            ),
            (
                json!({"http": {"POST": "/", "body": "{"}}),
                "INVALID_BODY",
                "http.body",
            ),
            (
                json!({"http": {"GET": "/", "headers": {"name": "host", "from": "x"}}}),
                "INVALID_HEADER",
                "http.headers[0].from",
            ),
            (
                json!({"http": {"GET": "/", "headers": {"name": "x", "value": "{"}}}),
                "INVALID_HEADER",
                "http.headers[0].value",
            ),
            (
                json!({"http": {"GET": "/"}, "batch": {"maxSize": 0}}),
                "INVALID_BATCH",
                "batch.maxSize",
            ),
            (
                json!({"http": {"GET": "/"}, "errors": {"message": "{"}}),
                "INVALID_ERRORS_MESSAGE",
                "errors.message",
            ),
            (
                json!({"http": {"GET": "/"}, "errors": {"extensions": "{"}}),
                "INVALID_ERRORS_MESSAGE",
                "errors.extensions",
            ),
            (
                json!({"http": {"GET": "/"}, "isSuccess": "{"}),
                "INVALID_IS_SUCCESS",
                "isSuccess",
            ),
        ] {
            args["selection"] = json!("$");
            if args.get("source").is_none() {
                args["source"] = json!("api");
            }
            let error = Connector::compile(
                ConnectVersion::V0_3,
                ConnectorPosition {
                    type_name: "Query".into(),
                    field_name: Some("item".into()),
                },
                args,
            )
            .unwrap_err();
            assert_eq!(error.code, code, "{error}");
            assert_eq!(error.argument.as_deref(), Some(argument), "{error}");
        }
        let error = Source::compile(ConnectVersion::V0_4, json!(null)).unwrap_err();
        assert_eq!(error.code, "GRAPHQL_ERROR");
        assert_eq!(error.argument, None);
    }

    #[test]
    fn source_headers_follow_router_transport_rules() {
        let compile = |header| {
            Source::compile(
                ConnectVersion::V0_4,
                json!({
                    "name": "api", "http": {"baseURL": "https://example.com", "headers": header}
                }),
            )
        };
        for header in [
            json!({"name": "Accept-Encoding", "value": "gzip"}),
            json!({"name": "host", "from": "x-host"}),
        ] {
            assert_eq!(compile(header).unwrap_err().code, "INVALID_HEADER");
        }
        assert!(compile(json!({"name": "proxy-connection", "value": "close"})).is_err());
    }
}
