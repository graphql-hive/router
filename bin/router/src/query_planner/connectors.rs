//! Connector declarations preserved by composition in `@join__directive`.

use std::{collections::HashMap, sync::Arc};

use graphql_tools::parser::schema::{Definition, Directive, TypeDefinition, Value};
pub(crate) use hive_federation_composition::connectors::{
    Argument, ConnectHttp, ConnectVersion, Connector, ConnectorPosition, Header, HeaderValue,
    Source, SourceHttp,
};
#[cfg(test)]
pub(crate) use hive_federation_composition::connectors::{ConnectorHttpMethod, Errors};

use super::{
    federation_spec::join_directive::JoinDirectiveDirective,
    state::supergraph_state::{SchemaDocument, SupergraphState},
};

pub(crate) mod expand;
pub(crate) mod mapping;

const CONNECT_SPEC: &str = "https://specs.apollo.dev/connect/";

type Literal<'a> = Value<'a, String>;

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
        let version = version.parse::<ConnectVersion>().map_err(|reason| {
            // the link url is operator text, only echo it when it looks like a version
            if version
                .strip_prefix('v')
                .and_then(|version| version.split_once('.'))
                .is_some_and(|(major, minor)| {
                    [major, minor]
                        .iter()
                        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                })
            {
                format!("{reason} {version}")
            } else {
                reason.to_owned()
            }
        })?;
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
                        let source =
                            Source::compile(link.version, directive_args(directive).map_err(fail)?)
                                .map_err(|error| fail(error.message))?;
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
                        let connector = Connector::compile_with(
                            link.version,
                            ConnectorPosition {
                                type_name: type_name.to_owned(),
                                field_name: field_name.map(str::to_owned),
                            },
                            directive_args(directive).map_err(fail)?,
                            |source| entry.sources.contains_key(source),
                        )
                        .map_err(|error| fail(error.message))?;
                        entry.connectors.push(Arc::new(connector));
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

fn directive_args(directive: &Directive<'_, String>) -> Result<Argument, String> {
    let args = argument(&directive.arguments, "args").ok_or("missing args")?;
    if !matches!(args, Value::Object(_)) {
        return Err("args must be an object".into());
    }
    directive_arg(args)
}

fn directive_arg(value: &Literal<'_>) -> Result<Argument, String> {
    match value {
        Value::Variable(v) => Err(format!(
            "variables are not supported in join__directive values (got ${v})"
        )),
        Value::Int(n) => Ok(Argument::int(n.as_i64().ok_or("int overflow")?)),
        Value::Float(f) => Argument::float(*f).ok_or_else(|| "invalid float for JSON".to_string()),
        Value::String(s) => Ok(Argument::string(s.as_str())),
        Value::Boolean(b) => Ok(Argument::bool(*b)),
        Value::Null => Ok(Argument::null()),
        Value::Enum(_) => Err("expected a string, not an enum literal".into()),
        Value::List(items) => items
            .iter()
            .map(directive_arg)
            .collect::<Result<_, _>>()
            .map(Argument::list),
        Value::Object(map) => {
            let mut fields: Vec<(String, Argument)> = Vec::with_capacity(map.len());
            for (k, v) in map {
                if fields.iter().any(|(name, _)| name == k) {
                    return Err(format!("duplicate object field {k}"));
                }
                fields.push((k.clone(), directive_arg(v)?));
            }
            Ok(Argument::object(fields))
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
        let object = |fields: Vec<(&str, Argument)>| {
            Argument::object(fields.into_iter().map(|(name, value)| (name.into(), value)))
        };
        let header = |name: &str| {
            Source::compile(
                ConnectVersion::V0_4,
                object(vec![
                    ("name", Argument::string("api")),
                    (
                        "http",
                        object(vec![
                            ("baseURL", Argument::string("https://example.com")),
                            (
                                "headers",
                                object(vec![
                                    ("name", Argument::string(name)),
                                    ("value", Argument::string("")),
                                ]),
                            ),
                        ]),
                    ),
                ]),
            )
        };
        assert!(header("proxy-connection").is_err());
        assert!(header("accept-encoding").is_err());
        assert!(header("host").is_ok());
    }
}
