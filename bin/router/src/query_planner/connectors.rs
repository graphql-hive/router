//! Connector declarations preserved by composition in `@join__directive`.

use std::collections::HashMap;

use graphql_tools::parser::schema::{Definition, Directive, Document, TypeDefinition, Value};
use serde::{de::DeserializeOwned, Deserialize};

use super::federation_spec::join_directive::{
    graphql_value_to_json, EnumLiterals, JoinDirectiveDirective,
};

pub mod mapping;

const CONNECT_SPEC: &str = "https://specs.apollo.dev/connect/";

type Literal<'a> = Value<'a, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectVersion {
    V0_1,
    V0_2,
    V0_3,
    V0_4,
}

#[derive(Debug)]
pub struct ConnectorDefinitions {
    /// Connector declarations keyed by the value of `join__Graph`, not the original subgraph name.
    pub graphs: HashMap<String, ConnectorGraph>,
}

#[derive(Debug)]
pub struct ConnectorGraph {
    pub subgraph: String,
    pub version: ConnectVersion,
    pub sources: HashMap<String, Source>,
    pub connectors: Vec<Connector>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ConnectorPosition {
    pub type_name: String,
    pub field_name: Option<String>,
}

#[derive(Debug)]
pub struct Connector {
    pub position: ConnectorPosition,
    pub id: Option<String>,
    pub source: Option<String>,
    pub selection: String,
    pub entity: bool,
    pub http: Option<ConnectHttp>,
    pub batch: Option<Batch>,
    pub errors: Option<Errors>,
    pub is_success: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Source {
    pub name: String,
    #[serde(deserialize_with = "deserialize_object")]
    pub http: SourceHttp,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    pub errors: Option<Errors>,
    pub is_success: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SourceHttp {
    #[serde(rename = "baseURL")]
    pub base_url: String,
    pub path: Option<String>,
    pub query_params: Option<String>,
    #[serde(default, deserialize_with = "deserialize_headers")]
    pub headers: Vec<Header>,
}

#[derive(Debug, Clone, Copy, serde::Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConnectorHttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl ConnectorHttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "ConnectHttpArguments")]
pub struct ConnectHttp {
    pub method: ConnectorHttpMethod,
    pub url: String,
    pub path: Option<String>,
    pub query_params: Option<String>,
    pub body: Option<String>,
    pub headers: Vec<Header>,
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
    headers: Vec<Header>,
}

impl TryFrom<ConnectHttpArguments> for ConnectHttp {
    type Error = &'static str;

    fn try_from(args: ConnectHttpArguments) -> Result<Self, Self::Error> {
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

#[derive(Debug, Deserialize)]
#[serde(try_from = "HeaderArguments")]
pub struct Header {
    pub name: String,
    pub value: HeaderValue,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HeaderValue {
    From(String),
    Value(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderArguments {
    name: String,
    from: Option<String>,
    value: Option<String>,
}

impl TryFrom<HeaderArguments> for Header {
    type Error = &'static str;

    fn try_from(args: HeaderArguments) -> Result<Self, Self::Error> {
        let value = match (args.from, args.value) {
            (Some(from), None) => HeaderValue::From(from),
            (None, Some(value)) => HeaderValue::Value(value),
            _ => return Err("header requires exactly one of from or value"),
        };
        Ok(Self {
            name: args.name,
            value,
        })
    }
}

fn deserialize_headers<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Header>, D::Error> {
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
pub struct Batch {
    pub max_size: Option<i32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Errors {
    pub message: Option<String>,
    pub extensions: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConnectArguments {
    id: Option<String>,
    source: Option<String>,
    selection: String,
    entity: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    http: Option<ConnectHttp>,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    batch: Option<Batch>,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    errors: Option<Errors>,
    is_success: Option<String>,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("invalid connector declaration at {coordinate}: {reason}")]
pub struct ConnectorLoadError {
    pub coordinate: String,
    pub reason: String,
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
            _ => return Err(format!("unsupported connect version {version}")),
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
    pub fn from_supergraph(
        document: &Document<'_, String>,
        subgraphs: &ahash::HashMap<String, String>,
    ) -> Result<Option<Self>, ConnectorLoadError> {
        let schema_directives = document.definitions.iter().filter_map(|def| match def {
            Definition::SchemaDefinition(schema) => Some(schema.directives.as_slice()),
            _ => None,
        });
        let mut links = HashMap::new();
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
        let mut definitions = Self {
            graphs: links
                .iter()
                .map(|(&graph, link)| {
                    (
                        graph.to_owned(),
                        ConnectorGraph {
                            subgraph: subgraphs[graph].clone(),
                            version: link.version,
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
                    coordinate: match (type_name, field_name) {
                        (Some(ty), Some(field)) => format!("{ty}.{field} @{name} ({subgraph})"),
                        (Some(ty), None) => format!("{ty} @{name} ({subgraph})"),
                        _ => format!("schema @{name} ({subgraph})"),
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
                        let source: Source = decode_args(directive).map_err(fail)?;
                        let name = source.name.clone();
                        if entry.sources.insert(name.clone(), source).is_some() {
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
                        entry.connectors.push(Connector {
                            position: ConnectorPosition {
                                type_name: type_name.to_owned(),
                                field_name: field_name.map(str::to_owned),
                            },
                            id: args.id,
                            source: args.source,
                            selection: args.selection,
                            entity: args.entity.unwrap_or_default(),
                            http: args.http,
                            batch: args.batch,
                            errors: args.errors,
                            is_success: args.is_success,
                        });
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
    serde_json::from_value(graphql_value_to_json(args, EnumLiterals::Reject)?)
        .map_err(|error| error.to_string())
}

fn is_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes
        .next()
        .is_some_and(|b| b == b'_' || b.is_ascii_alphabetic())
        && bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
}
