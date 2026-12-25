use std::collections::{BTreeMap, BTreeSet, HashMap};

use graphql_tools::parser::schema::{
    Definition, Directive, EnumValue, Type, TypeDefinition, Value,
};
pub(crate) use hive_federation_composition::connectors::SyntheticSubgraph;
use hive_federation_composition::connectors::{
    schema::{Argument, Field, Key, TypeKind},
    Expansion, SubgraphSchema,
};

use crate::query_planner::state::supergraph_state::SchemaDocument;

use super::{
    argument, connector_coordinate, ConnectorDefinitions, ConnectorGraph, ConnectorLoadError,
};

type Dir = Directive<'static, String>;
type Ty = TypeDefinition<'static, String>;
type Removed<'a> = HashMap<&'a str, &'a ConnectorGraph>;
type Service = (SyntheticSubgraph, SubgraphSchema);

/// Replaces connector subgraphs in the planning document and indexes their execution metadata by name.
pub(crate) fn expand(
    document: &SchemaDocument,
    definitions: &ConnectorDefinitions,
) -> Result<(SchemaDocument, BTreeMap<String, SyntheticSubgraph>), ConnectorLoadError> {
    let graphs = document
        .definitions
        .iter()
        .find_map(|def| match def {
            Definition::TypeDefinition(Ty::Enum(graphs)) if graphs.name == "join__Graph" => {
                Some(graphs)
            }
            _ => None,
        })
        .expect("connector links reference known graphs");
    let graph_ids = graphs
        .values
        .iter()
        .map(|value| value.name.clone())
        .collect();
    let names = graphs
        .values
        .iter()
        .flat_map(|value| &value.directives)
        .filter_map(|directive| string_arg(directive, "name").map(str::to_owned))
        .collect();
    let mut expansion = Expansion::new(graph_ids, names);
    let mut removed = HashMap::new();
    let mut services = Vec::new();
    for (origin, graph) in definitions.graphs.iter().collect::<BTreeMap<_, _>>() {
        if graph.connectors.is_empty() {
            continue;
        }
        removed.insert(origin.as_str(), graph);
        let schema = subgraph_schema(document, origin, graph);
        services.extend(expansion.expand(&schema).map_err(|error| {
            let position = &graph.connectors[error.connector_index].position;
            ConnectorLoadError {
                coordinate: connector_coordinate(
                    &position.type_name,
                    position.field_name.as_deref(),
                    &graph.connect_directive,
                    &graph.subgraph,
                ),
                reason: error.reason,
            }
        })?);
    }
    if graphs.values.len() - removed.len() + services.len() > usize::from(u16::MAX) + 1 {
        return Err(ConnectorLoadError {
            coordinate: "join__Graph".into(),
            reason: "too many subgraphs after connector expansion".into(),
        });
    }

    let mut placements = HashMap::<&str, Vec<&Service>>::new();
    for service in &services {
        for name in service.1.types.keys() {
            placements.entry(name).or_default().push(service);
        }
    }
    let all_services: Vec<_> = services.iter().collect();
    let mut rewritten = document.clone();
    for def in &mut rewritten.definitions {
        match def {
            Definition::SchemaDefinition(schema) => {
                rewrite_directives(&mut schema.directives, &removed, &all_services, |_| true);
            }
            Definition::TypeDefinition(Ty::Enum(graphs)) if graphs.name == "join__Graph" => {
                graphs
                    .values
                    .retain(|value| !removed.contains_key(value.name.as_str()));
                graphs
                    .values
                    .extend(services.iter().map(|(_, schema)| EnumValue {
                        position: Default::default(),
                        description: None,
                        name: schema.graph.clone(),
                        directives: vec![directive(
                            "join__graph",
                            [
                                ("name", Value::String(schema.name.clone())),
                                ("url", Value::String("none".into())),
                            ],
                        )],
                    }));
            }
            Definition::TypeDefinition(ty) => {
                let (name, directives, fields) = match ty {
                    Ty::Object(ty) => (&ty.name, &mut ty.directives, &mut ty.fields[..]),
                    Ty::Interface(ty) => (&ty.name, &mut ty.directives, &mut ty.fields[..]),
                    Ty::Union(ty) => (&ty.name, &mut ty.directives, &mut [][..]),
                    Ty::Enum(ty) => (&ty.name, &mut ty.directives, &mut [][..]),
                    Ty::Scalar(ty) => (&ty.name, &mut ty.directives, &mut [][..]),
                    Ty::InputObject(ty) => (&ty.name, &mut ty.directives, &mut [][..]),
                };
                let for_type = placements
                    .get(name.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let original_graphs: BTreeSet<_> = directives
                    .iter()
                    .filter(|dir| dir.name == "join__type")
                    .filter_map(graph_arg)
                    .map(str::to_owned)
                    .collect();
                if for_type.is_empty()
                    && original_graphs
                        .iter()
                        .all(|graph| !removed.contains_key(graph.as_str()))
                {
                    continue;
                }
                let implements: Vec<_> = directives
                    .iter()
                    .filter(|dir| dir.name == "join__implements")
                    .cloned()
                    .collect();
                rewrite_directives(directives, &removed, for_type, |_| true);
                for (metadata, schema) in for_type {
                    let ty = &schema.types[name];
                    let mut dir = graph_directive("join__type", &schema.graph);
                    if ty.interface_object {
                        dir.arguments
                            .push(("isInterfaceObject".into(), Value::Boolean(true)));
                    }
                    if ty.extension {
                        dir.arguments
                            .push(("extension".into(), Value::Boolean(true)));
                    }
                    if ty.keys.is_empty() && !ty.interface_object {
                        directives.push(dir);
                    } else {
                        for key in &ty.keys {
                            let mut keyed = dir.clone();
                            if !key.resolvable {
                                keyed
                                    .arguments
                                    .push(("resolvable".into(), Value::Boolean(false)));
                            }
                            keyed
                                .arguments
                                .push(("key".into(), Value::String(key.fields.clone())));
                            directives.push(keyed);
                        }
                    }
                    for dir in
                        join_directives(&implements, "join__implements", &metadata.origin_graph)
                    {
                        if string_arg(dir, "interface")
                            .is_some_and(|name| ty.implements.iter().any(|i| i == name))
                        {
                            directives.push(rebase(dir, &schema.graph));
                        }
                    }
                    for member in &ty.members {
                        directives.push(directive(
                            "join__unionMember",
                            [
                                ("graph", Value::Enum(schema.graph.clone())),
                                ("member", Value::String(member.clone())),
                            ],
                        ));
                    }
                }
                for field in fields {
                    rewrite_field(
                        (name, &field.name),
                        &mut field.directives,
                        &original_graphs,
                        &removed,
                        for_type,
                    );
                }
                match ty {
                    Ty::Enum(ty) => {
                        for value in &mut ty.values {
                            rewrite_directives(&mut value.directives, &removed, &[], |_| false);
                            for (_, schema) in for_type {
                                if schema.types[&ty.name].enum_values.contains(&value.name) {
                                    value
                                        .directives
                                        .push(graph_directive("join__enumValue", &schema.graph));
                                }
                            }
                        }
                    }
                    Ty::InputObject(ty) => {
                        for field in &mut ty.fields {
                            rewrite_field(
                                (&ty.name, &field.name),
                                &mut field.directives,
                                &original_graphs,
                                &removed,
                                for_type,
                            );
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    Ok((
        rewritten,
        services
            .into_iter()
            .map(|(metadata, schema)| (schema.name, metadata))
            .collect(),
    ))
}

fn subgraph_schema(
    document: &SchemaDocument,
    origin: &str,
    graph: &ConnectorGraph,
) -> SubgraphSchema {
    let mut schema = SubgraphSchema::new(origin.into(), graph.subgraph.clone(), graph.version);
    schema.query = Some("Query".into());
    schema.sources = graph
        .sources
        .iter()
        .map(|(name, source)| (name.clone(), source.clone()))
        .collect();
    schema.connectors.clone_from(&graph.connectors);
    for def in &document.definitions {
        let ty = match def {
            Definition::SchemaDefinition(def) => {
                schema.query.clone_from(&def.query);
                schema.mutation.clone_from(&def.mutation);
                schema.subscription.clone_from(&def.subscription);
                continue;
            }
            Definition::TypeDefinition(ty) => ty,
            _ => continue,
        };
        let (name, dirs, kind) = match ty {
            Ty::Object(ty) => (&ty.name, &ty.directives, TypeKind::Object),
            Ty::Interface(ty) => (&ty.name, &ty.directives, TypeKind::Interface),
            Ty::Union(ty) => (&ty.name, &ty.directives, TypeKind::Union),
            Ty::Enum(ty) => (&ty.name, &ty.directives, TypeKind::Enum),
            Ty::Scalar(ty) => (&ty.name, &ty.directives, TypeKind::Scalar),
            Ty::InputObject(ty) => (&ty.name, &ty.directives, TypeKind::InputObject),
        };
        let mut declarations = join_directives(dirs, "join__type", origin).peekable();
        if declarations.peek().is_none() {
            continue;
        }
        let mut local = hive_federation_composition::connectors::schema::TypeDefinition::new(kind);
        for dir in declarations {
            if bool_arg(dir, "isInterfaceObject") {
                local.kind = TypeKind::Object;
                local.interface_object = true;
            }
            local.extension |= bool_arg(dir, "extension");
            if let Some(key) = string_arg(dir, "key") {
                local.keys.push(Key {
                    fields: key.into(),
                    resolvable: !matches!(
                        argument(&dir.arguments, "resolvable"),
                        Some(Value::Boolean(false))
                    ),
                });
            }
        }
        local.implements = join_directives(dirs, "join__implements", origin)
            .filter_map(|dir| string_arg(dir, "interface").map(str::to_owned))
            .collect();
        local.members = join_directives(dirs, "join__unionMember", origin)
            .filter_map(|dir| string_arg(dir, "member").map(str::to_owned))
            .collect();
        let fields = match ty {
            Ty::Object(ty) => &ty.fields[..],
            Ty::Interface(ty) => &ty.fields[..],
            Ty::Enum(ty) => {
                for value in &ty.values {
                    if !value
                        .directives
                        .iter()
                        .any(|dir| dir.name == "join__enumValue")
                        || join_directives(&value.directives, "join__enumValue", origin)
                            .next()
                            .is_some()
                    {
                        local.enum_values.insert(value.name.clone());
                    }
                }
                &[]
            }
            Ty::InputObject(ty) => {
                for field in &ty.fields {
                    if let Some(mut input) =
                        subgraph_field(origin, &field.directives, &field.value_type)
                    {
                        input.default_value = field.default_value.as_ref().map(ToString::to_string);
                        local.fields.insert(field.name.clone(), input);
                    }
                }
                &[]
            }
            _ => &[],
        };
        for field in fields {
            if let Some(mut output) = subgraph_field(origin, &field.directives, &field.field_type) {
                for arg in &field.arguments {
                    output.arguments.insert(
                        arg.name.clone(),
                        Argument {
                            ty: arg.value_type.to_string(),
                            default_value: arg.default_value.as_ref().map(ToString::to_string),
                        },
                    );
                }
                local.fields.insert(field.name.clone(), output);
            }
        }
        schema.types.insert(name.clone(), local);
    }
    schema
}

fn subgraph_field(origin: &str, dirs: &[Dir], ty: &Type<'static, String>) -> Option<Field> {
    let declarations = || join_directives(dirs, "join__field", origin);
    if declarations().next().is_none() && dirs.iter().any(|dir| dir.name == "join__field") {
        return None;
    }
    let text = |key| {
        declarations()
            .find_map(|dir| string_arg(dir, key))
            .map(str::to_owned)
    };
    Some(Field {
        ty: text("type").unwrap_or_else(|| ty.to_string()),
        requires: text("requires"),
        provides: text("provides"),
        external: declarations()
            .find_map(|dir| match argument(&dir.arguments, "external") {
                Some(Value::Boolean(value)) => Some(*value),
                _ => None,
            })
            .unwrap_or(false),
        override_from: text("override"),
        override_label: text("overrideLabel"),
        overridden: dirs.iter().any(|dir| {
            dir.name == "join__field"
                && graph_arg(dir) != Some(origin)
                && (string_arg(dir, "override").is_some()
                    || string_arg(dir, "overrideLabel").is_some())
        }),
        ..Field::default()
    })
}

fn rewrite_field(
    coordinate: (&str, &str),
    directives: &mut Vec<Dir>,
    original_graphs: &BTreeSet<String>,
    removed: &Removed<'_>,
    services: &[&Service],
) {
    let original: Vec<_> = directives
        .iter()
        .filter(|dir| dir.name == "join__field")
        .cloned()
        .collect();
    rewrite_directives(directives, removed, services, |schema| {
        schema.types[coordinate.0].fields.contains_key(coordinate.1)
    });
    if original.is_empty() {
        for graph in original_graphs
            .iter()
            .filter(|graph| !removed.contains_key(graph.as_str()))
        {
            directives.push(graph_directive("join__field", graph));
        }
    }
    for (metadata, schema) in services {
        let Some(field) = schema.types[coordinate.0].fields.get(coordinate.1) else {
            continue;
        };
        let mut rewritten = original
            .iter()
            .find(|dir| graph_arg(dir) == Some(&metadata.origin_graph))
            .map(|dir| rebase(dir, &schema.graph))
            .unwrap_or_else(|| graph_directive("join__field", &schema.graph));
        // connector input dependencies are encoded in its entry key, and output coverage comes from the mapping
        rewritten
            .arguments
            .retain(|(name, _)| !matches!(name.as_str(), "requires" | "provides" | "external"));
        if field.external {
            rewritten.arguments.retain(|(name, _)| {
                !matches!(
                    name.as_str(),
                    "override" | "overrideLabel" | "usedOverridden"
                )
            });
            rewritten
                .arguments
                .push(("external".into(), Value::Boolean(true)));
        } else if let Some(provides) = &field.provides {
            rewritten
                .arguments
                .push(("provides".into(), Value::String(provides.clone())));
        }
        directives.push(rewritten);
    }
    if !directives.iter().any(|dir| dir.name == "join__field") {
        directives.push(directive("join__field", []));
    }
}

fn rewrite_directives(
    directives: &mut Vec<Dir>,
    removed: &Removed<'_>,
    services: &[&Service],
    include: impl Fn(&SubgraphSchema) -> bool,
) {
    directives.retain_mut(|dir| {
        if !dir.name.starts_with("join__") {
            return true;
        }
        if graph_arg(dir).is_some_and(|graph| removed.contains_key(graph)) {
            return false;
        }
        if dir.name != "join__directive" {
            return true;
        }
        let name = string_arg(dir, "name").unwrap_or_default().to_owned();
        let connect_link = name == "link" && is_connect_link(dir);
        let Some((_, graphs)) = dir.arguments.iter_mut().find(|(name, _)| name == "graphs") else {
            return true;
        };
        let list = match &*graphs {
            Value::List(list) => list.clone(),
            other => vec![other.clone()],
        };
        let mut updated = Vec::new();
        for value in list {
            let Value::Enum(graph) = &value else {
                updated.push(value);
                continue;
            };
            let Some(origin) = removed.get(graph.as_str()) else {
                updated.push(value);
                continue;
            };
            if connect_link || name == origin.connect_directive || name == origin.source_directive {
                continue;
            }
            let replacements = services
                .iter()
                .filter(|(metadata, schema)| &metadata.origin_graph == graph && include(schema))
                .map(|(_, schema)| Value::Enum(schema.graph.clone()));
            updated.extend(replacements);
        }
        let retain = !updated.is_empty();
        *graphs = Value::List(updated);
        retain
    });
}

fn is_connect_link(dir: &Dir) -> bool {
    let Some(Value::Object(args)) = argument(&dir.arguments, "args") else {
        return false;
    };
    matches!(argument(args, "url"), Some(Value::String(url)) if url.starts_with(super::CONNECT_SPEC))
}

fn join_directives<'a>(
    dirs: &'a [Dir],
    name: &'a str,
    graph: &'a str,
) -> impl Iterator<Item = &'a Dir> {
    dirs.iter()
        .filter(move |dir| dir.name == name && graph_arg(dir) == Some(graph))
}

fn graph_arg(dir: &Dir) -> Option<&str> {
    match argument(&dir.arguments, "graph") {
        Some(Value::Enum(graph)) => Some(graph),
        _ => None,
    }
}

fn string_arg<'a>(dir: &'a Dir, key: &str) -> Option<&'a str> {
    match argument(&dir.arguments, key) {
        Some(Value::String(text)) => Some(text),
        _ => None,
    }
}

fn bool_arg(dir: &Dir, key: &str) -> bool {
    matches!(argument(&dir.arguments, key), Some(Value::Boolean(true)))
}

fn graph_directive(name: &str, graph: &str) -> Dir {
    directive(name, [("graph", Value::Enum(graph.into()))])
}

fn directive<const N: usize>(name: &str, args: [(&str, Value<'static, String>); N]) -> Dir {
    Directive {
        position: Default::default(),
        name: name.into(),
        arguments: args
            .into_iter()
            .map(|(name, value)| (name.into(), value))
            .collect(),
    }
}

fn rebase(directive: &Dir, graph: &str) -> Dir {
    let mut directive = directive.clone();
    if let Some((_, id)) = directive
        .arguments
        .iter_mut()
        .find(|(name, _)| name == "graph")
    {
        *id = Value::Enum(graph.into());
    }
    directive
}
