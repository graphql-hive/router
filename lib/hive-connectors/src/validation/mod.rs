//! Composition checks for a single connector subgraph.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::{Connector, ConnectorPosition, Diagnostic, Header, Source, SubgraphSchema};

mod entity;
mod mappings;
mod schema;
mod selection;
#[cfg(test)]
mod tests;

/// Directive applications in the original subgraph, before GraphQL defaults are applied.
/// Each argument object uses the JSON representation accepted by [`Connector::compile`].
/// Preserve explicit nulls. Reject enum literals where strings are expected rather than
/// converting enum names to JSON strings.
#[derive(Clone, Debug, Default)]
pub struct Directives {
    /// All `@source` arguments in declaration order, including duplicate names.
    pub sources: Vec<Value>,
    /// All `@connect` positions and arguments in declaration order.
    pub connectors: Vec<(ConnectorPosition, Value)>,
    /// Set this for an explicit `@source` import, including an aliased import, or when the
    /// Connect link has an `as:` alias. Neither case produces `NO_SOURCE_IMPORT`.
    pub source_imported: bool,
    /// Original federation import names in link order, before aliasing.
    pub federation_imports: Vec<String>,
    /// The directive name as written on each key, in `TypeDefinition::keys` order by type.
    /// Omit a type if all its keys are spelled `@key`. Only that spelling participates in
    /// connector coverage checks. Keep aliased and namespaced keys in the schema for expansion.
    pub key_names: HashMap<String, Vec<String>>,
}

/// The declaration to which a diagnostic applies. All indices are zero-based.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Location {
    /// An index in [`Directives::sources`].
    Source(usize),
    /// An index in [`Directives::connectors`] and its schema coordinate.
    Connector(usize, ConnectorPosition),
    /// The Connect `@link` directive.
    ConnectLink,
    /// An index in [`Directives::federation_imports`].
    FederationImport(usize),
    /// A named GraphQL type.
    Type(String),
    /// A parent type and field name.
    Field(String, String),
    /// A type name and index in its list of `@key` directives.
    Key(String, usize),
}

/// Whether a diagnostic prevents composition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Severity {
    /// The subgraph cannot be composed.
    Error,
    /// The diagnostic is advisory.
    Warning,
}

impl Diagnostic {
    /// Returns the severity of this diagnostic.
    pub fn severity(&self) -> Severity {
        match self.code {
            "NO_SOURCE_IMPORT" => Severity::Warning,
            _ => Severity::Error,
        }
    }

    fn at(mut self, location: Location) -> Self {
        let argument = self.argument.as_deref().unwrap_or_default();
        let suffix = if argument.is_empty() {
            String::new()
        } else {
            format!("({argument}:)")
        };
        let coordinate = match &location {
            Location::Connector(_, position) => {
                let mut name = position.type_name.clone();
                if let Some(field) = &position.field_name {
                    name.push('.');
                    name.push_str(field);
                }
                format!("{name} @connect{suffix}")
            }
            Location::Source(index) => format!("@source[{index}]{suffix}"),
            Location::Type(name) => name.clone(),
            Location::Field(name, field) => format!("{name}.{field}"),
            Location::Key(name, _) => format!("{name} @key{suffix}"),
            Location::ConnectLink => "Connect @link".into(),
            Location::FederationImport(_) => "Federation @link(import:)".into(),
        };
        let message = self
            .message
            .strip_prefix(&format!("{argument}: "))
            .unwrap_or(&self.message);
        self.message = format!("{coordinate}: {message}");
        self.location = Some(Box::new(location));
        self
    }
}

/// Composition diagnostics and the declarations compiled during validation.
/// Both declaration lists are empty if any diagnostic has [`Severity::Error`].
#[derive(Debug)]
pub struct ValidationResult {
    /// All errors and warnings for this subgraph.
    pub diagnostics: Vec<Diagnostic>,
    /// Sources in declaration order, identified by [`Source::name`].
    pub sources: Vec<Source>,
    /// Connectors in declaration order, including each [`Connector::position`].
    pub connectors: Vec<Connector>,
}

pub(crate) fn check_connector_id(id: &str) -> Result<(), Diagnostic> {
    if id.is_empty()
        || id.as_bytes()[0].is_ascii_digit()
        || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err(Diagnostic::new(
            "INVALID_CONNECTOR_ID_NAME",
            "id",
            "id must be a GraphQL name",
        ));
    }
    Ok(())
}

/// Checks Hive Router's runtime restrictions after [`validate`] succeeds. Returns the first
/// load error for each invalid declaration, in source and connector declaration order.
///
/// Hive Router checks URL structure and dot segments, reserved transport headers, positive
/// batch sizes and source references, including those on requestless connectors. Origins
/// supplied by environment or configuration values also require a check after rendering.
pub fn check_runtime(schema: &SubgraphSchema, directives: &Directives) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let mut names = HashSet::new();
    for (index, args) in directives.sources.iter().enumerate() {
        if let Some(name) = args["name"].as_str() {
            names.insert(name);
        }
        if let Err(error) = Source::compile(schema.version, args.clone()) {
            diagnostics.push(error.at(Location::Source(index)));
        }
    }
    for (index, (position, args)) in directives.connectors.iter().enumerate() {
        let result =
            Connector::compile_with(schema.version, position.clone(), args.clone(), |name| {
                names.contains(name)
            })
            .and_then(|_| {
                if let Some(field) = &position.field_name {
                    schema.connector_field(&position.type_name, field)?;
                }
                Ok(())
            });
        if let Err(error) = result {
            diagnostics.push(error.at(Location::Connector(index, position.clone())));
        }
    }
    diagnostics
}

/// Validates the original directives against the local types and operation roots of a subgraph.
/// On success, use the returned declarations to populate the schema for [`crate::Expansion`].
/// For Hive Router compatibility, also run [`check_runtime`] before expansion.
///
/// Use the declared Connect version and include all user types, field arguments, external flags
/// and keys. Compiled `schema.sources` and `schema.connectors` are not required or consulted.
/// The caller reports `UNKNOWN_CONNECTORS_VERSION` for an unrecognized link version.
/// Include only types declared in the SDL, not federation additions such as `_Entity`.
/// Resolve operation roots, including implicit `Query`, and mark every field on an
/// `@external` type as external. Supply parsed, normalized key field sets without outer
/// braces or comments. Preserve inline fragments, which cannot match a connector key.
/// Argument paths use dots and zero-based list indices,
/// including `http.headers[0]` for a single header object. Offsets count bytes within
/// decoded strings. The caller maps these through escapes and block string indentation.
pub fn validate(schema: &SubgraphSchema, directives: Directives) -> ValidationResult {
    let mut diagnostics = Vec::new();
    let mut sources = Vec::new();
    let mut source_counts = HashMap::new();
    for (index, args) in directives.sources.into_iter().enumerate() {
        let location = Location::Source(index);
        let Some(name) = args.get("name").and_then(Value::as_str) else {
            let code = if args.get("name").is_some() {
                "INVALID_SOURCE_NAME"
            } else {
                "GRAPHQL_ERROR"
            };
            diagnostics.push(
                Diagnostic::new(code, "name", "a source name string is required").at(location),
            );
            continue;
        };
        if name.is_empty() {
            diagnostics.push(
                Diagnostic::new("EMPTY_SOURCE_NAME", "name", "source names cannot be empty")
                    .at(location.clone()),
            );
        } else if name.len() > 64
            || !name.as_bytes()[0].is_ascii_alphabetic()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            let reason =
                "use an ASCII letter followed by up to 63 letters, digits, underscores or hyphens";
            diagnostics
                .push(Diagnostic::new("INVALID_SOURCE_NAME", "name", reason).at(location.clone()));
        }
        let count = source_counts.entry(name.to_owned()).or_insert(0);
        *count += 1;
        if *count == 2 {
            diagnostics.push(
                Diagnostic::new(
                    "DUPLICATE_SOURCE_NAME",
                    "name",
                    format!("source {name:?} is declared more than once"),
                )
                .at(location.clone()),
            );
        }
        let errors = match Source::compile_for_validation(schema.version, args) {
            Ok(source) => {
                check_headers(&source.http.headers, &location, &mut diagnostics);
                let mut errors = Vec::new();
                if let Err((code, reason)) = source
                    .http
                    .base_url
                    .validate_composition_url(crate::mapping::UrlKind::Source)
                {
                    errors.push(Diagnostic::new(code, "http.baseURL", reason));
                }
                mappings::Context {
                    schema,
                    connector: None,
                }
                .source(&source, &mut errors);
                sources.push(source);
                errors
            }
            Err(errors) => errors,
        };
        diagnostics.extend(errors.into_iter().map(|error| error.at(location.clone())));
    }

    let by_name: HashMap<_, _> = sources.iter().map(|s| (s.name.as_str(), s)).collect();
    let source_errors = diagnostics.len();
    let mut connectors = Vec::new();
    let mut ids = HashMap::new();
    let mut seen = Vec::new();
    for (index, (position, args)) in directives.connectors.into_iter().enumerate() {
        let location = Location::Connector(index, position.clone());
        if position.field_name.is_none()
            && [&schema.query, &schema.mutation]
                .into_iter()
                .any(|root| root.as_ref() == Some(&position.type_name))
        {
            diagnostics.push(
                Diagnostic::new(
                    "CONNECT_ON_ROOT",
                    "",
                    "apply the connector to a field, not the query or mutation root",
                )
                .at(location),
            );
            continue;
        }
        let explicit_false = args.get("entity") == Some(&Value::Bool(false));
        let source_error = args["source"]
            .as_str()
            .filter(|name| args.get("http").is_some() && !source_counts.contains_key(*name))
            .map(|name| {
                let code = if source_counts.is_empty() {
                    "NO_SOURCES_DEFINED"
                } else {
                    "SOURCE_NAME_MISMATCH"
                };
                Diagnostic::new(
                    code,
                    "source",
                    format!("no @source named {name:?} is defined"),
                )
            });
        let connector =
            match Connector::compile_for_validation(schema.version, position, args, source_error) {
                Ok(connector) => connector,
                Err(errors) => {
                    diagnostics.extend(errors.into_iter().map(|error| error.at(location.clone())));
                    continue;
                }
            };
        if let Some(http) = &connector.http {
            if !check_headers(&http.headers, &location, &mut diagnostics) {
                continue;
            }
        }
        if let Some(id) = &connector.id {
            if let Err(error) = check_connector_id(id) {
                diagnostics.push(error.at(location.clone()));
            } else {
                let count = ids.entry(id.clone()).or_insert(0);
                *count += 1;
                if *count == 2 {
                    diagnostics.push(
                        Diagnostic::new(
                            "DUPLICATE_ID_NAME",
                            "id",
                            format!("connector id {id:?} is declared more than once"),
                        )
                        .at(location.clone()),
                    );
                }
            }
        }
        let mut errors = Vec::new();
        errors.extend(schema.entity(&connector, explicit_false).err());
        let context = mappings::Context {
            schema,
            connector: Some(&connector),
        };
        let source = connector
            .source
            .as_deref()
            .and_then(|name| by_name.get(name).copied());
        let result = context
            .connect(&connector, source, &mut errors)
            .and_then(|()| schema.selection(&connector, &mut seen));
        errors.extend(result.err());
        diagnostics.extend(errors.into_iter().map(|error| error.at(location.clone())));
        connectors.push(connector);
    }
    if diagnostics.len() == source_errors {
        diagnostics.extend(schema::check(
            schema,
            &directives.federation_imports,
            &directives.key_names,
            &connectors,
            seen,
        ));
    }
    if !directives.source_imported && diagnostics.iter().any(|d| d.code == "NO_SOURCES_DEFINED") {
        diagnostics.push(
            Diagnostic::new(
                "NO_SOURCE_IMPORT",
                "import",
                "import @source to declare a named source",
            )
            .at(Location::ConnectLink),
        );
    }
    if diagnostics.iter().any(|d| d.severity() == Severity::Error) {
        sources.clear();
        connectors.clear();
    }
    ValidationResult {
        diagnostics,
        sources,
        connectors,
    }
}

fn check_headers(
    headers: &[Header],
    location: &Location,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    let mut names = HashSet::new();
    for (index, header) in headers.iter().enumerate() {
        if !names.insert(&header.name) {
            diagnostics.push(
                Diagnostic::new(
                    "HTTP_HEADER_NAME_COLLISION",
                    &format!("http.headers[{index}].name"),
                    format!("duplicate header {}", header.name),
                )
                .at(location.clone()),
            );
        }
    }
    headers.len() == names.len()
}
