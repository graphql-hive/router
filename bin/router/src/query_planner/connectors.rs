//! Connector declarations preserved by composition in `@join__directive`.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use graphql_tools::parser::schema::{Definition, Directive, TypeDefinition, Value};
use http::HeaderName;
use serde::{de::DeserializeOwned, Deserialize};

use crate::executor::headers::sanitizer::is_denied_header;

use super::{
    federation_spec::join_directive::JoinDirectiveDirective,
    state::supergraph_state::{SchemaDocument, SupergraphState},
};

pub(crate) mod expand;
pub(crate) mod mapping;
use mapping::{Selection, StringTemplate, UrlKind};

const CONNECT_SPEC: &str = "https://specs.apollo.dev/connect/";

type Literal<'a> = Value<'a, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectVersion {
    V0_1,
    V0_2,
    V0_3,
    V0_4,
}

#[derive(Debug)]
pub struct ConnectorDefinitions {
    /// Connector declarations keyed by the value of `join__Graph`, not the original subgraph name.
    pub(crate) graphs: HashMap<String, ConnectorGraph>,
    /// Synthetic service name to its original declaration and derived key.
    pub(crate) synthetic: std::collections::BTreeMap<String, expand::SyntheticSubgraph>,
}

#[derive(Debug)]
pub(crate) struct ConnectorGraph {
    pub(crate) subgraph: String,
    pub(crate) version: ConnectVersion,
    connect_directive: String,
    source_directive: String,
    pub(crate) sources: HashMap<String, Arc<Source>>,
    pub(crate) connectors: Vec<Arc<Connector>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ConnectorPosition {
    pub(crate) type_name: String,
    pub(crate) field_name: Option<String>,
}

fn connector_coordinate(
    type_name: &str,
    field_name: Option<&str>,
    directive: &str,
    subgraph: &str,
) -> String {
    match field_name {
        Some(field) => format!("{type_name}.{field} @{directive} ({subgraph})"),
        None => format!("{type_name} @{directive} ({subgraph})"),
    }
}

#[derive(Debug)]
pub(crate) struct Connector {
    pub(crate) position: ConnectorPosition,
    pub(crate) source: Option<String>,
    pub(crate) selection: Selection,
    pub(crate) entity: bool,
    pub(crate) http: Option<ConnectHttp>,
    pub(crate) batch: Option<Batch>,
    pub(crate) errors: Option<Errors>,
    pub(crate) is_success: Option<Selection>,
}

impl Connector {
    pub(crate) fn effective_headers<'a>(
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
    pub(crate) fn request_selections<'a>(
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

    pub(crate) fn unnamed_header_namespaces(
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[serde(bound(deserialize = "S: DeserializeOwned, T: DeserializeOwned"))]
pub(crate) struct Source<S = Selection, T = StringTemplate> {
    pub(crate) name: String,
    #[serde(deserialize_with = "deserialize_object")]
    pub(crate) http: SourceHttp<S, T>,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    pub(crate) errors: Option<Errors<S>>,
    pub(crate) is_success: Option<S>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[serde(bound(deserialize = "S: DeserializeOwned, T: DeserializeOwned"))]
pub(crate) struct SourceHttp<S = Selection, T = StringTemplate> {
    #[serde(rename = "baseURL")]
    pub(crate) base_url: T,
    pub(crate) path: Option<S>,
    pub(crate) query_params: Option<S>,
    #[serde(default, deserialize_with = "deserialize_headers")]
    pub(crate) headers: Vec<Header<T>>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum ConnectorHttpMethod {
    Get,
    Post,
    Put,
    Patch,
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

#[derive(Debug, Deserialize)]
#[serde(
    try_from = "ConnectHttpArguments<S, T>",
    bound(deserialize = "S: DeserializeOwned, T: DeserializeOwned")
)]
pub(crate) struct ConnectHttp<S = Selection, T = StringTemplate> {
    pub(crate) method: ConnectorHttpMethod,
    pub(crate) url: T,
    pub(crate) path: Option<S>,
    pub(crate) query_params: Option<S>,
    pub(crate) body: Option<S>,
    pub(crate) headers: Vec<Header<T>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[serde(bound(deserialize = "S: DeserializeOwned, T: DeserializeOwned"))]
struct ConnectHttpArguments<S, T> {
    #[serde(rename = "GET")]
    get: Option<T>,
    #[serde(rename = "POST")]
    post: Option<T>,
    #[serde(rename = "PUT")]
    put: Option<T>,
    #[serde(rename = "PATCH")]
    patch: Option<T>,
    #[serde(rename = "DELETE")]
    delete: Option<T>,
    path: Option<S>,
    query_params: Option<S>,
    body: Option<S>,
    #[serde(default, deserialize_with = "deserialize_headers")]
    headers: Vec<Header<T>>,
}

impl<S, T> TryFrom<ConnectHttpArguments<S, T>> for ConnectHttp<S, T> {
    type Error = &'static str;

    fn try_from(args: ConnectHttpArguments<S, T>) -> Result<Self, Self::Error> {
        use ConnectorHttpMethod::*;
        let mut methods = [
            (Get, args.get),
            (Post, args.post),
            (Put, args.put),
            (Patch, args.patch),
            (Delete, args.delete),
        ]
        .into_iter()
        .filter_map(|(method, url)| Some((method, url?)));
        let reason = "http requires exactly one HTTP method";
        let (method, url) = methods.next().ok_or(reason)?;
        if methods.next().is_some() {
            return Err(reason);
        }
        Ok(Self {
            method,
            url,
            path: args.path,
            query_params: args.query_params,
            body: args.body,
            headers: args.headers,
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(
    try_from = "HeaderArguments<T>",
    bound(deserialize = "T: DeserializeOwned")
)]
pub(crate) struct Header<T = StringTemplate> {
    pub(crate) name: HeaderName,
    pub(crate) value: HeaderValue<T>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HeaderValue<T = StringTemplate> {
    From(HeaderName),
    Value(T),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderArguments<T> {
    name: String,
    from: Option<String>,
    value: Option<T>,
}

impl<T> TryFrom<HeaderArguments<T>> for Header<T> {
    type Error = &'static str;

    fn try_from(args: HeaderArguments<T>) -> Result<Self, Self::Error> {
        let name = HeaderName::try_from(args.name).map_err(|_| "invalid header name")?;
        // connectors may still override host
        if is_transport_header(&name) && name != http::header::HOST {
            return Err("header is reserved for the HTTP transport");
        }
        let value = match (args.from, args.value) {
            (Some(from), None) => {
                if matches!(name.as_str(), "content-type" | "accept" | "host") {
                    return Err("header does not support from");
                }
                HeaderValue::From(
                    HeaderName::try_from(from).map_err(|_| "invalid from header name")?,
                )
            }
            (None, Some(value)) => HeaderValue::Value(value),
            _ => return Err("header requires exactly one of from or value"),
        };
        Ok(Self { name, value })
    }
}

/// Returns true for headers that the connector HTTP client manages itself, so neither connector
/// declarations nor router header rules may set or propagate them.
pub(crate) fn is_transport_header(name: &HeaderName) -> bool {
    is_denied_header(name) || name == http::header::ACCEPT_ENCODING
}

fn deserialize_headers<'de, T: DeserializeOwned, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Header<T>>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(Vec::new());
    }
    match value {
        serde_json::Value::Array(headers) => headers.into_iter().map(decode_object).collect(),
        value => decode_object(value).map(|header| vec![header]),
    }
}

fn decode_object<T: DeserializeOwned, E: serde::de::Error>(
    value: serde_json::Value,
) -> Result<T, E> {
    if !value.is_object() {
        return Err(E::custom("expected an object"));
    }
    serde_json::from_value(value).map_err(E::custom)
}

fn deserialize_object<'de, T: DeserializeOwned, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    decode_object(serde_json::Value::deserialize(deserializer)?)
}

fn deserialize_optional_object<'de, T: DeserializeOwned, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::<serde_json::Value>::deserialize(deserializer)?
        .map(decode_object)
        .transpose()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Batch {
    pub(crate) max_size: Option<i32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Errors<S = Selection> {
    pub(crate) message: Option<S>,
    pub(crate) extensions: Option<S>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConnectArguments {
    // accepted and type-checked, unused at runtime
    #[serde(rename = "id")]
    _id: Option<String>,
    source: Option<String>,
    selection: String,
    entity: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    http: Option<ConnectHttp<String, String>>,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    batch: Option<Batch>,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    errors: Option<Errors<String>>,
    is_success: Option<String>,
}

impl Source<String, String> {
    fn compile(self, version: ConnectVersion) -> Result<Source, String> {
        let base_url = parse_template(version, "http.baseURL", &self.http.base_url)?;
        base_url
            .validate_url(UrlKind::Source)
            .map_err(|reason| format!("http.baseURL: {reason}"))?;
        Ok(Source {
            name: self.name,
            http: SourceHttp {
                base_url,
                path: parse_optional_selection(version, "http.path", self.http.path)?,
                query_params: parse_optional_selection(
                    version,
                    "http.queryParams",
                    self.http.query_params,
                )?,
                headers: compile_headers(version, self.http.headers)?,
            },
            errors: compile_errors(version, self.errors)?,
            is_success: parse_optional_selection(version, "isSuccess", self.is_success)?,
        })
    }
}

impl ConnectHttp<String, String> {
    fn compile(self, version: ConnectVersion, has_source: bool) -> Result<ConnectHttp, String> {
        let argument = format!("http.{}", http::Method::from(self.method));
        let url = parse_template(version, &argument, &self.url)?;
        url.validate_url(if has_source {
            UrlKind::SourcedConnect
        } else {
            UrlKind::SourcelessConnect
        })
        .map_err(|reason| format!("{argument}: {reason}"))?;
        Ok(ConnectHttp {
            method: self.method,
            url,
            path: parse_optional_selection(version, "http.path", self.path)?,
            query_params: parse_optional_selection(version, "http.queryParams", self.query_params)?,
            body: parse_optional_selection(version, "http.body", self.body)?,
            headers: compile_headers(version, self.headers)?,
        })
    }
}

fn compile_errors(
    version: ConnectVersion,
    errors: Option<Errors<String>>,
) -> Result<Option<Errors>, String> {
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

fn compile_headers(
    version: ConnectVersion,
    headers: Vec<Header<String>>,
) -> Result<Vec<Header>, String> {
    headers
        .into_iter()
        .enumerate()
        .map(|(index, header)| {
            let value = match header.value {
                HeaderValue::From(name) => HeaderValue::From(name),
                HeaderValue::Value(value) => HeaderValue::Value(parse_template(
                    version,
                    &format!("http.headers[{index}].value"),
                    &value,
                )?),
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
) -> Result<Selection, String> {
    Selection::parse(value, version).map_err(|error| format!("{argument}: {error}"))
}

fn parse_optional_selection(
    version: ConnectVersion,
    argument: &str,
    value: Option<String>,
) -> Result<Option<Selection>, String> {
    value
        .as_deref()
        .map(|value| parse_selection(version, argument, value))
        .transpose()
}

fn parse_template(
    version: ConnectVersion,
    argument: &str,
    value: &str,
) -> Result<StringTemplate, String> {
    StringTemplate::parse(value, version).map_err(|error| format!("{argument}: {error}"))
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("invalid connector declaration at {coordinate}: {reason}")]
pub struct ConnectorLoadError {
    pub(crate) coordinate: String,
    pub(crate) reason: String,
}

struct ConnectLink {
    source: String,
    connect: String,
    version: ConnectVersion,
}

impl ConnectLink {
    fn parse(version: &str, args: &[(String, Literal<'_>)]) -> Result<Self, String> {
        let version = match version {
            "v0.1" => ConnectVersion::V0_1,
            "v0.2" => ConnectVersion::V0_2,
            "v0.3" => ConnectVersion::V0_3,
            "v0.4" => ConnectVersion::V0_4,
            // the link url is operator text, only echo it when it looks like a version
            _ if version
                .strip_prefix('v')
                .and_then(|version| version.split_once('.'))
                .is_some_and(|(major, minor)| {
                    [major, minor]
                        .iter()
                        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                }) =>
            {
                return Err(format!("unsupported connect version {version}"))
            }
            _ => return Err("unsupported connect version".into()),
        };
        let namespace = match argument(args, "as") {
            None | Some(Value::Null) => "connect",
            Some(Value::String(namespace)) if is_name(namespace) => namespace,
            _ => return Err("connect link 'as' must be a namespace name".into()),
        };
        let mut source = None;
        let mut connect = None;
        if let Some(imports) = argument(args, "import").filter(|v| !matches!(v, Value::Null)) {
            for import in list_or_single(imports) {
                let (name, alias) = match import {
                    Value::String(name) => (name, name),
                    Value::Object(import) => {
                        let Some(Value::String(name)) = argument(import, "name") else {
                            return Err("link import 'name' must be a string".into());
                        };
                        match argument(import, "as") {
                            Some(Value::String(alias)) => (name, alias),
                            None | Some(Value::Null) => (name, name),
                            _ => return Err("link import 'as' must be a string".into()),
                        }
                    }
                    _ => return Err("link import must be a string or an object".into()),
                };
                let slot = match name.as_str() {
                    "@source" => &mut source,
                    "@connect" => &mut connect,
                    _ => continue,
                };
                let alias = alias
                    .strip_prefix('@')
                    .filter(|name| is_name(name))
                    .ok_or("directive import must start with @ followed by a name")?;
                if slot.replace(alias.to_owned()).is_some() {
                    return Err(format!("duplicate import of {name}"));
                }
            }
        }
        let source = source.unwrap_or_else(|| format!("{namespace}__source"));
        let connect = connect.unwrap_or_else(|| namespace.to_owned());
        if source == connect {
            return Err("source and connect must have distinct directive names".into());
        }
        Ok(Self {
            source,
            connect,
            version,
        })
    }
}

impl ConnectorDefinitions {
    pub(crate) fn from_supergraph(
        document: &SchemaDocument,
    ) -> Result<Option<Self>, ConnectorLoadError> {
        let schema_directives = document.definitions.iter().filter_map(|def| match def {
            Definition::SchemaDefinition(schema) => Some(schema.directives.as_slice()),
            _ => None,
        });
        let mut links = HashMap::new();
        let mut subgraphs = None;
        for directive in schema_directives.clone().flatten() {
            if directive.name != JoinDirectiveDirective::NAME
                || !matches!(argument(&directive.arguments, "name"), Some(Value::String(name)) if name == "link")
            {
                continue;
            }
            let Some(Value::Object(args)) = argument(&directive.arguments, "args") else {
                continue;
            };
            let Some(Value::String(url)) = argument(args, "url") else {
                continue;
            };
            let Some(version) = url.strip_prefix(CONNECT_SPEC) else {
                continue;
            };
            let graphs = directive_graphs(directive).map_err(|reason| ConnectorLoadError {
                coordinate: "schema @link(connect)".into(),
                reason,
            })?;
            let subgraphs = subgraphs.get_or_insert_with(|| {
                SupergraphState::extract_subgraph_names_and_endpoints(document).0
            });
            for graph in graphs {
                let subgraph = subgraphs.get(graph);
                let fail = |reason| ConnectorLoadError {
                    coordinate: format!(
                        "schema @link(connect) ({})",
                        subgraph.map_or(graph, String::as_str)
                    ),
                    reason,
                };
                if subgraph.is_none() {
                    return Err(fail("unknown graph".into()));
                }
                let link = ConnectLink::parse(version, args).map_err(fail)?;
                if links.insert(graph, link).is_some() {
                    return Err(fail("duplicate connect link".into()));
                }
            }
        }
        if links.is_empty() {
            return Ok(None);
        }
        let subgraphs = subgraphs.expect("connect links reference known subgraphs");
        let mut definitions = Self {
            synthetic: Default::default(),
            graphs: links
                .iter()
                .map(|(&graph, link)| {
                    (
                        graph.to_owned(),
                        ConnectorGraph {
                            subgraph: subgraphs[graph].clone(),
                            version: link.version,
                            connect_directive: link.connect.clone(),
                            source_directive: link.source.clone(),
                            sources: HashMap::new(),
                            connectors: Vec::new(),
                        },
                    )
                })
                .collect(),
        };

        let mut read = |directives: &[Directive<'_, String>],
                        type_name: Option<&str>,
                        field_name: Option<&str>|
         -> Result<(), ConnectorLoadError> {
            for directive in directives {
                if directive.name != JoinDirectiveDirective::NAME {
                    continue;
                }
                let Some(Value::String(name)) = argument(&directive.arguments, "name") else {
                    continue;
                };
                if !links
                    .values()
                    .any(|link| &link.source == name || &link.connect == name)
                {
                    continue;
                }
                let context = |subgraph: &str, reason| ConnectorLoadError {
                    coordinate: match type_name {
                        Some(ty) => connector_coordinate(ty, field_name, name, subgraph),
                        None => format!("schema @{name} ({subgraph})"),
                    },
                    reason,
                };
                for graph in directive_graphs(directive)
                    .map_err(|reason| context("join__directive", reason))?
                {
                    let subgraph = subgraphs.get(graph);
                    let fail = |reason| context(subgraph.map_or(graph, String::as_str), reason);
                    if subgraph.is_none() {
                        return Err(fail("unknown graph".into()));
                    }
                    let Some(link) = links.get(graph) else {
                        continue;
                    };
                    let entry = definitions
                        .graphs
                        .get_mut(graph)
                        .expect("graph initialized from link");
                    if name == &link.source {
                        if type_name.is_some() {
                            return Err(fail("source must be declared on the schema".into()));
                        }
                        let source: Source<String, String> =
                            decode_args(directive).map_err(fail)?;
                        let source = source.compile(link.version).map_err(fail)?;
                        let name = source.name.clone();
                        if entry
                            .sources
                            .insert(name.clone(), Arc::new(source))
                            .is_some()
                        {
                            return Err(fail(format!("duplicate source {name}")));
                        }
                    } else if name == &link.connect {
                        let type_name = type_name.ok_or_else(|| {
                            fail("connect must be declared on a type or field".into())
                        })?;
                        let args: ConnectArguments = decode_args(directive).map_err(fail)?;
                        if args.http.is_none() && link.version != ConnectVersion::V0_4 {
                            return Err(fail("http is required before connect v0.4".into()));
                        }
                        if let Some(source) = args
                            .source
                            .as_ref()
                            .filter(|source| !entry.sources.contains_key(*source))
                        {
                            return Err(fail(format!("unknown source {source}")));
                        }
                        if args
                            .batch
                            .as_ref()
                            .and_then(|batch| batch.max_size)
                            .is_some_and(|size| size <= 0)
                        {
                            return Err(fail("batch.maxSize must be positive".into()));
                        }
                        let has_source = args.source.is_some();
                        entry.connectors.push(Arc::new(Connector {
                            position: ConnectorPosition {
                                type_name: type_name.to_owned(),
                                field_name: field_name.map(str::to_owned),
                            },
                            source: args.source,
                            selection: parse_selection(link.version, "selection", &args.selection)
                                .map_err(fail)?,
                            entity: args.entity.unwrap_or_default(),
                            http: args
                                .http
                                .map(|http| http.compile(link.version, has_source))
                                .transpose()
                                .map_err(fail)?,
                            batch: args.batch,
                            errors: compile_errors(link.version, args.errors).map_err(fail)?,
                            is_success: parse_optional_selection(
                                link.version,
                                "isSuccess",
                                args.is_success,
                            )
                            .map_err(fail)?,
                        }));
                    }
                }
            }
            Ok(())
        };

        for directives in schema_directives {
            read(directives, None, None)?;
        }
        for definition in &document.definitions {
            let (name, directives, fields) = match definition {
                Definition::TypeDefinition(TypeDefinition::Object(object)) => {
                    (&object.name, &object.directives, &object.fields)
                }
                Definition::TypeDefinition(TypeDefinition::Interface(interface)) => {
                    (&interface.name, &interface.directives, &interface.fields)
                }
                _ => continue,
            };
            read(directives, Some(name), None)?;
            for field in fields {
                read(&field.directives, Some(name), Some(&field.name))?;
            }
        }
        Ok(Some(definitions))
    }
}

fn argument<'a, 'doc>(
    arguments: &'a [(String, Literal<'doc>)],
    key: &str,
) -> Option<&'a Literal<'doc>> {
    arguments
        .iter()
        .find_map(|(name, value)| (name == key).then_some(value))
}

fn directive_graphs<'a>(directive: &'a Directive<'_, String>) -> Result<Vec<&'a str>, String> {
    let graphs = argument(&directive.arguments, "graphs")
        .map(list_or_single)
        .filter(|graphs| !graphs.is_empty())
        .ok_or("graphs must identify at least one join__Graph value")?;
    graphs
        .iter()
        .map(|value| match value {
            Value::Enum(graph) => Ok(graph.as_str()),
            _ => Err("graphs entries must be join__Graph enum values".into()),
        })
        .collect()
}

fn list_or_single<'a, 'doc>(value: &'a Literal<'doc>) -> &'a [Literal<'doc>] {
    match value {
        Value::List(values) => values,
        value => std::slice::from_ref(value),
    }
}

fn decode_args<T: DeserializeOwned>(directive: &Directive<'_, String>) -> Result<T, String> {
    let args = argument(&directive.arguments, "args").ok_or("missing args")?;
    if !matches!(args, Value::Object(_)) {
        return Err("args must be an object".into());
    }
    serde_json::from_value(graphql_value_to_json(args)?).map_err(|error| {
        let error = error.to_string();
        // type, value and variant errors quote the offending value, keep only what was expected
        match error.rsplit_once(", expected ") {
            Some((found, expected)) if !found.starts_with("unknown field") => {
                format!("invalid value, expected {expected}")
            }
            _ => error,
        }
    })
}

fn graphql_value_to_json(value: &Literal<'_>) -> Result<serde_json::Value, String> {
    match value {
        Value::Variable(v) => Err(format!(
            "variables are not supported in join__directive values (got ${v})"
        )),
        Value::Int(n) => Ok(serde_json::Value::Number(serde_json::Number::from(
            n.as_i64().ok_or("int overflow")?,
        ))),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .ok_or_else(|| "invalid float for JSON".to_string()),
        Value::String(s) => Ok(serde_json::Value::String(s.clone())),
        Value::Boolean(b) => Ok(serde_json::Value::Bool(*b)),
        Value::Null => Ok(serde_json::Value::Null),
        Value::Enum(_) => Err("expected a string, not an enum literal".into()),
        Value::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(graphql_value_to_json(item)?);
            }
            Ok(serde_json::Value::Array(out))
        }
        Value::Object(map) => {
            let mut obj = serde_json::Map::new();
            for (k, v) in map {
                if obj.insert(k.clone(), graphql_value_to_json(v)?).is_some() {
                    return Err(format!("duplicate object field {k}"));
                }
            }
            Ok(serde_json::Value::Object(obj))
        }
    }
}

fn is_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes
        .next()
        .is_some_and(|b| b == b'_' || b.is_ascii_alphabetic())
        && bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdl_headers_reject_transport_headers_except_host() {
        let header = |name: &str| {
            Header::<String>::try_from(HeaderArguments {
                name: name.into(),
                from: None,
                value: Some(String::new()),
            })
        };
        assert!(header("proxy-connection").is_err());
        assert!(header("accept-encoding").is_err());
        assert!(header("host").is_ok());
    }
}
