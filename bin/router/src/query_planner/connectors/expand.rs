use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use graphql_tools::parser::schema::{
    Definition, Directive, EnumValue, Field, Type, TypeDefinition, Value,
};

use crate::query_planner::state::supergraph_state::SchemaDocument;

use super::{
    argument, connector_coordinate,
    mapping::{OutputShape, Selection, StringTemplate, VariablePath},
    ConnectVersion, Connector, ConnectorDefinitions, ConnectorGraph, ConnectorLoadError,
    HeaderValue,
};

type Dir = Directive<'static, String>;
type Ty = TypeDefinition<'static, String>;
type Fields = BTreeMap<String, FieldSet>;
type Types<'a> = HashMap<&'a str, &'a Ty>;
type Removed<'a> = HashMap<&'a str, &'a ConnectorGraph>;

#[derive(Default)]
struct FieldSet(Fields);

impl FieldSet {
    fn extend_selection(
        &mut self,
        selections: &[graphql_tools::parser::query::Selection<'static, String>],
    ) -> Result<(), String> {
        for selection in selections {
            let graphql_tools::parser::query::Selection::Field(field) = selection else {
                return Err("connector requirements must select fields".into());
            };
            if field.alias.is_some() || !field.arguments.is_empty() || !field.directives.is_empty()
            {
                return Err(format!(
                    "unsupported connector requirement on {}",
                    field.name
                ));
            }
            self.0
                .entry(field.name.clone())
                .or_default()
                .extend_selection(&field.selection_set.items)?;
        }
        Ok(())
    }

    fn insert(&mut self, path: &[String]) {
        if let Some((first, rest)) = path.split_first() {
            self.0.entry(first.clone()).or_default().insert(rest);
        }
    }

    fn render(&self) -> String {
        self.0
            .iter()
            .map(|(name, children)| {
                if children.0.is_empty() {
                    name.clone()
                } else {
                    format!("{name} {{ {} }}", children.render())
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SyntheticSubgraph {
    pub(crate) origin_graph: String,
    pub(crate) origin_name: String,
    pub(crate) connector_index: usize,
    pub(crate) coordinate: String,
    pub(crate) key: Option<String>,
    pub(crate) batch_key: Vec<Vec<String>>,
    /// The `@interfaceObject` types in the connector's output. The connector returns them
    /// without a concrete `__typename`, which another subgraph resolves.
    pub(crate) interface_objects: BTreeSet<String>,
}

#[derive(Default)]
struct Placement {
    output: Option<BTreeSet<String>>,
    external: BTreeSet<String>,
}

struct Service {
    id: String,
    name: String,
    metadata: SyntheticSubgraph,
    entries: BTreeSet<String>,
    types: BTreeMap<String, Placement>,
    members: BTreeMap<String, BTreeSet<String>>,
    provides: BTreeMap<(String, String), String>,
}

struct Coverage {
    ty: String,
    fields: BTreeMap<String, Coverage>,
    members: BTreeMap<String, Coverage>,
}

impl Coverage {
    fn path_local(&self, service: &Service, types: &Types<'_>) -> String {
        let mut additions = Vec::new();
        for (field, coverage) in &self.fields {
            let mut children = coverage.path_local(service, types);
            let globally_available = service.types[&self.ty]
                .output
                .as_ref()
                .is_some_and(|fields| fields.contains(field));
            if !globally_available {
                if lookup_field(types, &self.ty, field).is_ok_and(|field| {
                    field.directives.iter().any(|dir| {
                        dir.name == "join__field"
                            && (string_arg(dir, "override").is_some()
                                || string_arg(dir, "overrideLabel").is_some())
                    })
                }) {
                    continue;
                }
                if children.is_empty()
                    && types
                        .get(coverage.ty.as_str())
                        .is_some_and(|ty| is_composite(ty))
                {
                    children = "__typename".into();
                }
            }
            if !children.is_empty() {
                additions.push(format!("{field} {{ {children} }}"));
            } else if !globally_available {
                additions.push(field.clone());
            }
        }
        for (member, coverage) in &self.members {
            let children = coverage.path_local(service, types);
            if !children.is_empty() {
                additions.push(format!("... on {member} {{ {children} }}"));
            }
        }
        additions.join(" ")
    }
}

pub(crate) fn expand(
    document: &SchemaDocument,
    definitions: &ConnectorDefinitions,
) -> Result<(SchemaDocument, BTreeMap<String, SyntheticSubgraph>), ConnectorLoadError> {
    let types: Types<'_> = document
        .definitions
        .iter()
        .filter_map(|def| match def {
            Definition::TypeDefinition(ty) => Some((type_parts(ty).0.as_str(), ty)),
            _ => None,
        })
        .collect();
    let mut roots = BTreeSet::from(["Query"]);
    if let Some(schema) = document.definitions.iter().find_map(|def| match def {
        Definition::SchemaDefinition(schema) => Some(schema),
        _ => None,
    }) {
        roots = [&schema.query, &schema.mutation, &schema.subscription]
            .into_iter()
            .filter_map(|root| root.as_deref())
            .collect();
    }
    let Some(Ty::Enum(graphs)) = types.get("join__Graph") else {
        unreachable!("connector links reference known graphs")
    };
    let mut graph_ids: HashSet<_> = graphs
        .values
        .iter()
        .map(|value| value.name.clone())
        .collect();
    let mut names: HashSet<_> = graphs
        .values
        .iter()
        .flat_map(|value| &value.directives)
        .filter_map(|directive| string_arg(directive, "name").map(str::to_owned))
        .collect();
    let mut removed = HashMap::new();
    let mut services = Vec::new();
    for (origin, graph) in definitions.graphs.iter().collect::<BTreeMap<_, _>>() {
        if graph.connectors.is_empty() {
            continue;
        }
        removed.insert(origin.as_str(), graph);
        let mut positions = HashMap::new();
        for (index, connector) in graph.connectors.iter().enumerate() {
            let position = &connector.position;
            let fail = |reason| ConnectorLoadError {
                coordinate: connector_coordinate(
                    &position.type_name,
                    position.field_name.as_deref(),
                    &graph.connect_directive,
                    &graph.subgraph,
                ),
                reason,
            };
            let occurrence = positions
                .entry((&position.type_name, &position.field_name))
                .or_insert(0);
            let subgraph = &graph.subgraph;
            let ty = &position.type_name;
            let (name, coordinate) = match &position.field_name {
                Some(field) => (
                    format!("{subgraph}_{ty}_{field}_{occurrence}"),
                    format!("{subgraph}:{ty}.{field}[{occurrence}]"),
                ),
                None => (
                    format!("{subgraph}_{ty}_{occurrence}"),
                    format!("{subgraph}:{ty}[{occurrence}]"),
                ),
            };
            *occurrence += 1;
            if !names.insert(name.clone()) {
                return Err(fail(format!(
                    "synthetic subgraph name {name} is already in use"
                )));
            }
            let mut n = services.len();
            let id = loop {
                let id = format!("CONNECTOR_{n}");
                if graph_ids.insert(id.clone()) {
                    break id;
                }
                n += 1;
            };
            let mut service = Service {
                id,
                name,
                metadata: SyntheticSubgraph {
                    origin_graph: origin.clone(),
                    origin_name: graph.subgraph.clone(),
                    connector_index: index,
                    coordinate,
                    key: None,
                    batch_key: Vec::new(),
                    interface_objects: BTreeSet::new(),
                },
                entries: BTreeSet::new(),
                types: BTreeMap::new(),
                members: BTreeMap::new(),
                provides: BTreeMap::new(),
            };
            service
                .build(&types, &roots, graph, connector)
                .map_err(fail)?;
            services.push(service);
        }
    }
    if graphs.values.len() - removed.len() + services.len() > usize::from(u16::MAX) + 1 {
        return Err(ConnectorLoadError {
            coordinate: "join__Graph".into(),
            reason: "too many subgraphs after connector expansion".into(),
        });
    }

    let mut placements = HashMap::<&str, Vec<&Service>>::new();
    for service in &services {
        for name in service.types.keys() {
            placements.entry(name).or_default().push(service);
        }
    }
    let all_services: Vec<_> = services.iter().collect();
    let mut rewritten = document.clone();
    for def in &mut rewritten.definitions {
        match def {
            Definition::SchemaDefinition(schema) => {
                rewrite_directives(&mut schema.directives, &removed, &all_services, |service| {
                    Some(service.id.as_str())
                });
            }
            Definition::TypeDefinition(Ty::Enum(graphs)) if graphs.name == "join__Graph" => {
                graphs
                    .values
                    .retain(|value| !removed.contains_key(value.name.as_str()));
                graphs
                    .values
                    .extend(services.iter().map(|service| EnumValue {
                        position: Default::default(),
                        description: None,
                        name: service.id.clone(),
                        directives: vec![directive(
                            "join__graph",
                            [
                                ("name", Value::String(service.name.clone())),
                                ("url", Value::String("none".into())),
                            ],
                        )],
                    }));
            }
            Definition::TypeDefinition(ty) => {
                let (name, originals) = type_parts(ty);
                let for_type = placements
                    .get(name.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let original_graphs: BTreeSet<_> = originals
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
                let original = types[name.as_str()];
                let (name, directives, fields) = match ty {
                    Ty::Object(ty) => (&ty.name, &mut ty.directives, &mut ty.fields[..]),
                    Ty::Interface(ty) => (&ty.name, &mut ty.directives, &mut ty.fields[..]),
                    Ty::Union(ty) => (&ty.name, &mut ty.directives, &mut [][..]),
                    Ty::Enum(ty) => (&ty.name, &mut ty.directives, &mut [][..]),
                    Ty::Scalar(ty) => (&ty.name, &mut ty.directives, &mut [][..]),
                    Ty::InputObject(ty) => (&ty.name, &mut ty.directives, &mut [][..]),
                };
                rewrite_directives(directives, &removed, for_type, |service| {
                    Some(service.id.as_str())
                });
                for service in for_type {
                    let origin = service.metadata.origin_graph.as_str();
                    let mut dir = graph_directive("join__type", &service.id);
                    let is_interface_object =
                        join_directives(originals_for(original), "join__type", origin)
                            .any(|dir| bool_arg(dir, "isInterfaceObject"));
                    if is_interface_object {
                        dir.arguments
                            .push(("isInterfaceObject".into(), Value::Boolean(true)));
                    }
                    if join_directives(originals_for(original), "join__type", origin)
                        .any(|dir| bool_arg(dir, "extension"))
                    {
                        dir.arguments
                            .push(("extension".into(), Value::Boolean(true)));
                    }
                    if is_interface_object && !service.entries.contains(name) {
                        dir.arguments
                            .push(("resolvable".into(), Value::Boolean(false)));
                        for key in join_directives(originals_for(original), "join__type", origin)
                            .filter_map(|dir| string_arg(dir, "key"))
                        {
                            let mut keyed = dir.clone();
                            keyed
                                .arguments
                                .push(("key".into(), Value::String(key.into())));
                            directives.push(keyed);
                        }
                    } else {
                        if service.entries.contains(name) {
                            if let Some(key) = &service.metadata.key {
                                dir.arguments
                                    .push(("key".into(), Value::String(key.clone())));
                            }
                        }
                        directives.push(dir);
                    }
                    for dir in join_directives(originals_for(original), "join__implements", origin)
                    {
                        if string_arg(dir, "interface")
                            .is_some_and(|interface| service.types.contains_key(interface))
                        {
                            directives.push(rebase(dir, &service.id));
                        }
                    }
                    if matches!(original, Ty::Union(_)) {
                        for member in service.members.get(name).into_iter().flatten() {
                            directives.push(directive(
                                "join__unionMember",
                                [
                                    ("graph", Value::Enum(service.id.clone())),
                                    ("member", Value::String(member.clone())),
                                ],
                            ));
                        }
                    }
                }
                for field in fields {
                    rewrite_field(
                        (name, &field.name),
                        &mut field.directives,
                        &original_graphs,
                        &removed,
                        for_type,
                        |service| {
                            let placement = &service.types[name];
                            if placement
                                .output
                                .as_ref()
                                .is_some_and(|fields| fields.contains(&field.name))
                            {
                                Some(false)
                            } else if placement.external.contains(&field.name) {
                                Some(true)
                            } else {
                                None
                            }
                        },
                    );
                }
                match (ty, original) {
                    (Ty::Enum(ty), Ty::Enum(original)) => {
                        for (value, original) in ty.values.iter_mut().zip(&original.values) {
                            rewrite_directives(&mut value.directives, &removed, &[], |_| None);
                            for service in for_type {
                                let has_explicit = original
                                    .directives
                                    .iter()
                                    .any(|dir| dir.name == "join__enumValue");
                                if !has_explicit
                                    || join_directives(
                                        &original.directives,
                                        "join__enumValue",
                                        &service.metadata.origin_graph,
                                    )
                                    .next()
                                    .is_some()
                                {
                                    value
                                        .directives
                                        .push(graph_directive("join__enumValue", &service.id));
                                }
                            }
                        }
                    }
                    (Ty::InputObject(ty), _) => {
                        for field in &mut ty.fields {
                            let implicit =
                                !field.directives.iter().any(|dir| dir.name == "join__field");
                            let owners: HashSet<_> = field
                                .directives
                                .iter()
                                .filter(|dir| dir.name == "join__field")
                                .filter_map(graph_arg)
                                .map(str::to_owned)
                                .collect();
                            rewrite_field(
                                (&ty.name, &field.name),
                                &mut field.directives,
                                &original_graphs,
                                &removed,
                                for_type,
                                |service| {
                                    (implicit || owners.contains(&service.metadata.origin_graph))
                                        .then_some(false)
                                },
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
            .map(|service| (service.name, service.metadata))
            .collect(),
    ))
}

impl Service {
    fn build(
        &mut self,
        types: &Types<'_>,
        roots: &BTreeSet<&str>,
        graph: &ConnectorGraph,
        connector: &Connector,
    ) -> Result<(), String> {
        let parent = connector.position.type_name.as_str();
        let is_root = roots.contains(parent);
        let output = if let Some(field_name) = &connector.position.field_name {
            let field = lookup_field(types, parent, field_name)?;
            let output = field_type(field, &self.metadata.origin_graph);
            self.types.entry(parent.into()).or_default().output =
                Some(BTreeSet::from([field_name.clone()]));
            for arg in &field.arguments {
                self.add_input_type(types, inner_type(&arg.value_type));
            }
            output
        } else {
            parent.into()
        };
        let shape = connector.selection.output_shape();
        let coverage = self.add_output(types, &output, &shape)?;
        // retain fields specific to this landing without exposing them on other paths to the type
        if let Some(field) = &connector.position.field_name {
            let provides = coverage.path_local(self, types);
            if !provides.is_empty() {
                self.provides
                    .insert((parent.into(), field.clone()), provides);
            }
        } else {
            for (field, coverage) in &coverage.fields {
                let provides = coverage.path_local(self, types);
                if !provides.is_empty() {
                    self.provides
                        .insert((parent.into(), field.clone()), provides);
                }
            }
        }
        let entry = if connector.entity {
            Some(inner_type_name(&output))
        } else if !is_root {
            Some(parent)
        } else {
            None
        };
        if let Some(entry) = entry {
            let paths = input_paths(graph, connector);
            if connector.position.field_name.is_none() {
                self.metadata.batch_key = paths
                    .iter()
                    .filter(|path| path.variable == "batch")
                    .map(|path| path.path.clone())
                    .collect();
            }
            let mut fields = FieldSet::default();
            let mut required = paths
                .into_iter()
                .filter(|path| match path.variable.as_str() {
                    "args" => connector.entity,
                    "this" | "batch" => !connector.entity,
                    _ => false,
                });
            for path in &mut required {
                if path.path.is_empty() {
                    return Err(format!(
                        "cannot derive an entity key from the whole ${} variable",
                        path.variable
                    ));
                }
                fields.insert(&path.path);
            }
            if !connector.entity {
                if let Some(field) = &connector.position.field_name {
                    let field = lookup_field(types, parent, field)?;
                    if let Some(requires) = join_directives(
                        &field.directives,
                        "join__field",
                        &self.metadata.origin_graph,
                    )
                    .find_map(|dir| string_arg(dir, "requires"))
                    {
                        use graphql_tools::parser::query::{Definition, OperationDefinition};
                        let document = crate::query_planner::utils::parsing::safe_parse_operation(
                            &format!("{{ {requires} }}"),
                        )
                        .map_err(|err| format!("invalid requires: {err}"))?;
                        let [Definition::Operation(OperationDefinition::SelectionSet(selection))] =
                            document.definitions.as_slice()
                        else {
                            return Err("invalid connector requirements".into());
                        };
                        fields.extend_selection(&selection.items)?;
                    }
                }
            }
            if fields.0.is_empty() {
                if graph.version != ConnectVersion::V0_4 || connector.entity {
                    return Err("entity connector has no statically known key fields".into());
                }
                fields.insert(&["__typename".into()]);
            }
            self.add_key_fields(types, entry, &fields)?;
            let mut implementers = BTreeSet::new();
            if let Some(def @ Ty::Interface(_)) = types.get(entry) {
                let origin = self.metadata.origin_graph.as_str();
                if !join_directives(originals_for(def), "join__type", origin)
                    .any(|dir| bool_arg(dir, "isInterfaceObject"))
                {
                    implementers.extend(interface_implementers(types, def, origin));
                }
            }
            for implementer in implementers {
                self.add_key_fields(types, implementer, &fields)?;
                self.entries.insert(implementer.into());
            }
            self.entries.insert(entry.into());
            self.metadata.key = Some(fields.render());
        }
        Ok(())
    }

    fn add_output(
        &mut self,
        types: &Types<'_>,
        ty: &str,
        shape: &OutputShape,
    ) -> Result<Coverage, String> {
        let name = inner_type_name(ty);
        let mut coverage = Coverage {
            ty: name.into(),
            fields: BTreeMap::new(),
            members: BTreeMap::new(),
        };
        let mut items = Vec::new();
        output_items(shape, &mut items);
        let placement = self.types.entry(name.into()).or_default();
        let Some(def) = types.get(name) else {
            return Ok(coverage);
        };
        let is_interface_object = join_directives(
            originals_for(def),
            "join__type",
            &self.metadata.origin_graph,
        )
        .any(|dir| bool_arg(dir, "isInterfaceObject"));
        if is_interface_object {
            self.metadata.interface_objects.insert(name.into());
        }
        let mut by_member = BTreeMap::<&str, Vec<OutputShape>>::new();
        if matches!(def, Ty::Interface(_) | Ty::Union(_)) && !is_interface_object {
            let origin = self.metadata.origin_graph.as_str();
            for &item in &items {
                let OutputShape::Object(fields) = item else {
                    continue;
                };
                match fields.get("__typename") {
                    Some(OutputShape::StringLiteral(member)) => {
                        if !abstract_member(types, def, member, origin) {
                            return Err(format!(
                                "{member} is not a member of {name} in the connector subgraph"
                            ));
                        }
                        by_member.entry(member).or_default().push(item.clone());
                    }
                    Some(_) => {
                        return Err(format!("{name} output needs a statically known __typename"));
                    }
                    None if matches!(def, Ty::Interface(_)) => {
                        let stub = OutputShape::Object(
                            output_fields(def)
                                .iter()
                                .filter_map(|field| {
                                    fields
                                        .get(&field.name)
                                        .map(|shape| (field.name.clone(), shape.clone()))
                                })
                                .collect(),
                        );
                        for member in interface_implementers(types, def, origin) {
                            by_member.entry(member).or_default().push(stub.clone());
                        }
                    }
                    None => {}
                }
            }
        }
        let mut fields = BTreeMap::<&str, Vec<OutputShape>>::new();
        if !matches!(def, Ty::Union(_)) {
            for field in output_fields(def) {
                let mut shapes = Vec::new();
                // an opaque value can supply a named scalar field, but cannot establish child fields
                if !items.is_empty()
                    && items.iter().all(|item| {
                        if let OutputShape::Object(named) = item {
                            if let Some(shape) = named
                                .get(&field.name)
                                .filter(|shape| **shape != OutputShape::Missing)
                            {
                                shapes.push(shape.clone());
                                return true;
                            }
                        }
                        false
                    })
                {
                    fields.insert(&field.name, shapes);
                }
            }
        }
        if is_composite(def) {
            let names = fields
                .keys()
                .map(|name| (*name).to_owned())
                .collect::<BTreeSet<_>>();
            placement.external.extend(names.iter().cloned());
            placement.output = Some(match placement.output.take() {
                Some(existing) => existing.intersection(&names).cloned().collect(),
                None => names,
            });
        }
        let origin = self.metadata.origin_graph.clone();
        for (name, shapes) in fields {
            let field = lookup_field(types, inner_type_name(ty), name)?;
            let children = self.add_output(
                types,
                &field_type(field, &origin),
                &OutputShape::OneOf(shapes),
            )?;
            coverage.fields.insert(name.into(), children);
            for arg in &field.arguments {
                self.add_input_type(types, inner_type(&arg.value_type));
            }
        }
        for (member, shapes) in by_member {
            self.members
                .entry(name.into())
                .or_default()
                .insert(member.into());
            let children = self.add_output(types, member, &OutputShape::OneOf(shapes))?;
            coverage.members.insert(member.into(), children);
        }
        if !is_interface_object {
            for edge in join_directives(originals_for(def), "join__implements", &origin) {
                if let Some(interface) = string_arg(edge, "interface") {
                    self.types.entry(interface.into()).or_default();
                }
            }
        }
        Ok(coverage)
    }

    fn add_key_fields(
        &mut self,
        types: &Types<'_>,
        ty: &str,
        fields: &FieldSet,
    ) -> Result<(), String> {
        for (name, children) in &fields.0 {
            self.types.entry(ty.into()).or_default();
            if name == "__typename" && children.0.is_empty() {
                continue;
            }
            let field = lookup_field(types, ty, name)?;
            let target = field_type(field, &self.metadata.origin_graph);
            let target = inner_type_name(&target);
            let composite = types.get(target).is_some_and(|ty| is_composite(ty));
            if composite == children.0.is_empty() {
                return Err(format!("cannot derive a complete key path for {ty}.{name}"));
            }
            self.types
                .get_mut(ty)
                .unwrap()
                .external
                .insert(name.clone());
            self.types.entry(target.into()).or_default();
            self.add_key_fields(types, target, children)?;
        }
        Ok(())
    }

    fn add_input_type(&mut self, types: &Types<'_>, name: &str) {
        if self.types.contains_key(name) {
            return;
        }
        self.types.insert(name.into(), Placement::default());
        if let Some(Ty::InputObject(input)) = types.get(name) {
            for field in &input.fields {
                self.add_input_type(types, inner_type(&field.value_type));
            }
        }
    }
}

fn input_paths(graph: &ConnectorGraph, connector: &Connector) -> BTreeSet<VariablePath> {
    let mut paths = BTreeSet::new();
    let mut add = |mappings: Vec<&Selection>, templates: Vec<&StringTemplate>| {
        for selection in mappings
            .into_iter()
            .chain(templates.into_iter().flat_map(StringTemplate::expressions))
        {
            paths.extend(selection.variable_paths());
        }
    };
    let mut mappings = vec![&connector.selection];
    let mut templates = Vec::new();
    if let Some(http) = &connector.http {
        mappings.extend(&http.path);
        mappings.extend(&http.query_params);
        mappings.extend(&http.body);
        templates.push(&http.url);
    }
    let source = connector
        .source
        .as_ref()
        .and_then(|name| graph.sources.get(name))
        .map(|source| &source.http);
    if let Some(source) = source {
        mappings.extend(&source.path);
        mappings.extend(&source.query_params);
        templates.push(&source.base_url);
    }
    templates.extend(connector.effective_headers(source).filter_map(
        |header| match &header.value {
            HeaderValue::Value(template) => Some(template),
            HeaderValue::From(_) => None,
        },
    ));
    add(mappings, templates);
    paths
}

fn rewrite_field(
    coordinate: (&str, &str),
    directives: &mut Vec<Dir>,
    original_graphs: &BTreeSet<String>,
    removed: &Removed<'_>,
    services: &[&Service],
    placement: impl Fn(&Service) -> Option<bool>,
) {
    let original: Vec<_> = directives
        .iter()
        .filter(|dir| dir.name == "join__field")
        .cloned()
        .collect();
    rewrite_directives(directives, removed, services, |service| {
        placement(service).map(|_| service.id.as_str())
    });
    if original.is_empty() {
        for graph in original_graphs
            .iter()
            .filter(|graph| !removed.contains_key(graph.as_str()))
        {
            directives.push(graph_directive("join__field", graph));
        }
    }
    for service in services {
        let Some(external) = placement(service) else {
            continue;
        };
        let mut rewritten = original
            .iter()
            .find(|dir| graph_arg(dir) == Some(&service.metadata.origin_graph))
            .map(|dir| rebase(dir, &service.id))
            .unwrap_or_else(|| graph_directive("join__field", &service.id));
        // connector input dependencies are encoded in its entry key, and output coverage comes from the mapping
        rewritten
            .arguments
            .retain(|(name, _)| !matches!(name.as_str(), "requires" | "provides" | "external"));
        if external {
            rewritten.arguments.retain(|(name, _)| {
                !matches!(
                    name.as_str(),
                    "override" | "overrideLabel" | "usedOverridden"
                )
            });
            rewritten
                .arguments
                .push(("external".into(), Value::Boolean(true)));
        } else if let Some(provides) = service
            .provides
            .get(&(coordinate.0.into(), coordinate.1.into()))
        {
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

fn rewrite_directives<'a>(
    directives: &mut Vec<Dir>,
    removed: &Removed<'_>,
    services: &[&'a Service],
    target: impl Fn(&'a Service) -> Option<&'a str>,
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
                .filter(|service| &service.metadata.origin_graph == graph)
                .filter_map(|service| target(service).map(|id| Value::Enum(id.into())));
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

fn output_items<'a>(shape: &'a OutputShape, items: &mut Vec<&'a OutputShape>) {
    match shape {
        OutputShape::Array(item) => output_items(item, items),
        OutputShape::OneOf(alternatives) => {
            for item in alternatives {
                output_items(item, items);
            }
        }
        OutputShape::Null | OutputShape::Missing => {}
        other => items.push(other),
    }
}

fn interface_implementers<'a, 'b>(
    types: &'b Types<'a>,
    interface: &'b Ty,
    graph: &'b str,
) -> impl Iterator<Item = &'a str> + 'b {
    types.iter().filter_map(move |(&name, ty)| {
        (matches!(ty, Ty::Object(_)) && abstract_member(types, interface, name, graph))
            .then_some(name)
    })
}

fn abstract_member(types: &Types<'_>, ty: &Ty, member: &str, graph: &str) -> bool {
    match ty {
        Ty::Union(union) => join_directives(&union.directives, "join__unionMember", graph)
            .any(|dir| string_arg(dir, "member") == Some(member)),
        Ty::Interface(interface) => types.get(member).is_some_and(|member| {
            join_directives(originals_for(member), "join__implements", graph)
                .any(|dir| string_arg(dir, "interface") == Some(&interface.name))
        }),
        _ => false,
    }
}

fn lookup_field<'a>(
    types: &Types<'a>,
    ty: &str,
    field: &str,
) -> Result<&'a Field<'static, String>, String> {
    types
        .get(ty)
        .and_then(|def| output_fields(def).iter().find(|f| f.name == field))
        .ok_or_else(|| format!("unknown field {ty}.{field}"))
}

fn is_composite(ty: &Ty) -> bool {
    matches!(ty, Ty::Object(_) | Ty::Interface(_) | Ty::Union(_))
}

fn output_fields(ty: &Ty) -> &[Field<'static, String>] {
    match ty {
        Ty::Object(ty) => &ty.fields,
        Ty::Interface(ty) => &ty.fields,
        _ => &[],
    }
}

fn field_type(field: &Field<'static, String>, graph: &str) -> String {
    join_directives(&field.directives, "join__field", graph)
        .find_map(|dir| string_arg(dir, "type"))
        .map(str::to_owned)
        .unwrap_or_else(|| field.field_type.to_string())
}

fn inner_type_name(ty: &str) -> &str {
    ty.trim_matches(|ch| matches!(ch, '[' | ']' | '!'))
}

fn inner_type<'a>(ty: &'a Type<'static, String>) -> &'a str {
    match ty {
        Type::NamedType(name) => name,
        Type::ListType(ty) | Type::NonNullType(ty) => inner_type(ty),
    }
}

fn type_parts(ty: &Ty) -> (&String, &[Dir]) {
    match ty {
        Ty::Object(ty) => (&ty.name, &ty.directives),
        Ty::Interface(ty) => (&ty.name, &ty.directives),
        Ty::Union(ty) => (&ty.name, &ty.directives),
        Ty::Enum(ty) => (&ty.name, &ty.directives),
        Ty::Scalar(ty) => (&ty.name, &ty.directives),
        Ty::InputObject(ty) => (&ty.name, &ty.directives),
    }
}

fn originals_for(ty: &Ty) -> &[Dir] {
    type_parts(ty).1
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
