use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::{
    mapping::{OutputShape, Selection, VariablePath},
    schema::{split_type_ref, Field, Key, TypeDefinition, TypeKind},
    ConnectVersion, Connector, SubgraphSchema,
};

#[cfg(test)]
mod tests;

/// The original declaration and execution metadata of a synthetic subgraph.
#[derive(Debug, PartialEq, Eq)]
pub struct SyntheticSubgraph {
    /// The graph identifier of the original subgraph.
    pub origin_graph: String,
    /// The original subgraph name.
    pub origin_name: String,
    /// The index into the original schema's connector declarations.
    pub connector_index: usize,
    /// The connector coordinate, including its zero-based occurrence at this position.
    pub coordinate: String,
    /// The derived entity key, if the connector resolves representations.
    pub key: Option<String>,
    /// The paths read from `$batch` to match responses to input representations.
    pub batch_key: Vec<Vec<String>>,
    /// The `@interfaceObject` types in the connector's output. The connector returns them
    /// without a concrete `__typename`, which another subgraph resolves.
    pub interface_objects: BTreeSet<String>,
}

/// A failure to expand one declaration in the original subgraph.
#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
pub struct ExpansionError {
    /// The index of the failing declaration in the schema's connector list.
    pub connector_index: usize,
    /// The reason this connector cannot be expanded.
    pub reason: String,
}

/// Allocates unique graph identifiers and names across one supergraph expansion.
///
/// `CONNECTOR_n` identifiers depend on processing order and are local to each consumer.
/// Never correlate them across consumers. Use synthetic names or coordinates instead:
/// their occurrence indices depend only on declaration order at the same position.
///
/// Expansion assumes valid declarations. Mapped fields the subgraph does not declare are left
/// out of the synthetic subgraphs instead of being reported, so run connector validation first.
pub struct Expansion {
    graph_ids: HashSet<String>,
    names: HashSet<String>,
    next_id: usize,
}

impl Expansion {
    /// Reserves the identifiers and names of all original subgraphs, including non-connectors.
    pub fn new(graph_ids: HashSet<String>, names: HashSet<String>) -> Self {
        Self {
            graph_ids,
            names,
            next_id: 0,
        }
    }

    /// Expands one subgraph into a synthetic schema per connector, in declaration order.
    /// Reuse this allocator across subgraphs in graph identifier order. Discard it on error.
    pub fn expand(
        &mut self,
        source: &SubgraphSchema,
    ) -> Result<Vec<(SyntheticSubgraph, SubgraphSchema)>, ExpansionError> {
        let mut positions = HashMap::new();
        let mut services = Vec::new();
        for (index, connector) in source.connectors.iter().enumerate() {
            let fail = |reason| ExpansionError {
                connector_index: index,
                reason,
            };
            let position = &connector.position;
            let occurrence = positions
                .entry((&position.type_name, &position.field_name))
                .or_insert(0);
            let subgraph = &source.name;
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
            if !self.names.insert(name.clone()) {
                return Err(fail(format!(
                    "synthetic subgraph name {name} is already in use"
                )));
            }
            let id = loop {
                let id = format!("CONNECTOR_{}", self.next_id);
                self.next_id += 1;
                if self.graph_ids.insert(id.clone()) {
                    break id;
                }
            };
            let mut service = Service {
                source,
                schema: SubgraphSchema::new(id, name, source.version),
                metadata: SyntheticSubgraph {
                    origin_graph: source.graph.clone(),
                    origin_name: source.name.clone(),
                    connector_index: index,
                    coordinate,
                    key: None,
                    batch_key: Vec::new(),
                    interface_objects: BTreeSet::new(),
                },
                outputs: BTreeSet::new(),
                remaining: 10_000,
            };
            service.build(connector).map_err(fail)?;
            services.push((service.metadata, service.schema));
        }
        Ok(services)
    }
}

struct Service<'a> {
    source: &'a SubgraphSchema,
    schema: SubgraphSchema,
    metadata: SyntheticSubgraph,
    outputs: BTreeSet<String>,
    remaining: usize,
}

struct Coverage {
    ty: String,
    fields: BTreeMap<String, Coverage>,
    members: BTreeMap<String, Coverage>,
}

impl Coverage {
    fn path_local(&self, schema: &SubgraphSchema) -> String {
        let mut additions = Vec::new();
        for (field, coverage) in &self.fields {
            let mut children = coverage.path_local(schema);
            let definition = &schema.types[&self.ty].fields[field];
            if definition.external {
                if definition.overridden
                    || definition.override_from.is_some()
                    || definition.override_label.is_some()
                {
                    continue;
                }
                if children.is_empty()
                    && schema
                        .types
                        .get(&coverage.ty)
                        .is_some_and(TypeDefinition::is_composite)
                {
                    children = "__typename".into();
                }
            }
            if !children.is_empty() {
                additions.push(format!("{field} {{ {children} }}"));
            } else if definition.external {
                additions.push(field.clone());
            }
        }
        for (member, coverage) in &self.members {
            let children = coverage.path_local(schema);
            if !children.is_empty() {
                additions.push(format!("... on {member} {{ {children} }}"));
            }
        }
        additions.join(" ")
    }
}

impl Service<'_> {
    fn build(&mut self, connector: &Connector) -> Result<(), String> {
        let source = self.source;
        let parent = connector.position.type_name.as_str();
        let output = if let Some(field_name) = &connector.position.field_name {
            let field = source.lookup_field(parent, field_name).map_err(|_| {
                format!(
                    "connector subgraph {} does not declare field {parent}.{field_name}",
                    source.name
                )
            })?;
            self.add_type(parent);
            for arg in field.arguments.values() {
                self.add_type(split_type_ref(&arg.ty).0);
            }
            split_type_ref(&field.ty).0
        } else {
            parent
        };
        let shape = connector.selection.output_shape();
        let coverage = self.add_output(output, &shape)?;
        if let Some(field) = &connector.position.field_name {
            let parent_type = self.schema.types.get_mut(parent).unwrap();
            if self.outputs.contains(parent) {
                // the mapping also lands on the parent, so only the connector field can be common
                for (name, output) in &mut parent_type.fields {
                    output.external |= name != field;
                }
            }
            parent_type.fields.insert(
                field.clone(),
                source.types[parent].fields[field].synthetic(false),
            );
            self.add_provides(parent, field, &coverage);
        } else {
            for (field, coverage) in &coverage.fields {
                self.add_provides(parent, field, coverage);
            }
        }
        let defaults = connector
            .source
            .as_ref()
            .and_then(|name| source.sources.get(name))
            .map(|s| &s.http);
        let paths = connector
            .request_selections(defaults, true)
            .flat_map(Selection::variable_paths);
        if let Some((entry, variable, required)) = connector.entity_entry(source, paths) {
            if variable == "batch" {
                self.metadata.batch_key = required.iter().map(|path| path.path.clone()).collect();
            }
            let mut fields = FieldSet::from_paths(required.iter())?;
            if variable != "args" {
                if let Some(field) = &connector.position.field_name {
                    if let Some(requires) = &source.lookup_field(parent, field)?.requires {
                        fields.extend_selection(&mut requires.as_str(), 0)?;
                    }
                }
            }
            if fields.0.is_empty() {
                if source.version != ConnectVersion::V0_4 || variable == "args" {
                    return Err("entity connector has no statically known key fields".into());
                }
                fields.insert(&["__typename".into()]);
            }
            let key = fields.render();
            for name in std::iter::once(entry).chain(source.implementers(entry)) {
                self.add_key_fields(name, &fields)?;
                let ty = self
                    .schema
                    .types
                    .get_mut(name)
                    .ok_or_else(|| format!("unknown type {name}"))?;
                ty.keys = vec![Key {
                    fields: key.clone(),
                    resolvable: true,
                }];
            }
            self.metadata.key = Some(key);
        }
        let types = &mut self.schema.types;
        let included = types.keys().cloned().collect::<BTreeSet<_>>();
        self.schema.query = source.query.clone().filter(|name| included.contains(name));
        self.schema.mutation = source
            .mutation
            .clone()
            .filter(|name| included.contains(name));
        self.schema.subscription = source
            .subscription
            .clone()
            .filter(|name| included.contains(name));
        for ty in types.values_mut() {
            ty.implements.retain(|name| included.contains(name));
            for field in ty.fields.values_mut().filter(|field| field.external) {
                field.override_from = None;
                field.override_label = None;
                field.provides = None;
            }
        }
        Ok(())
    }

    fn add_provides(&mut self, parent: &str, name: &str, coverage: &Coverage) {
        // retain fields specific to this landing without exposing them on other paths to the type
        let provides = coverage.path_local(&self.schema);
        if !provides.is_empty() {
            if let Some(field) = self
                .schema
                .types
                .get_mut(parent)
                .and_then(|ty| ty.fields.get_mut(name))
            {
                field.provides = Some(provides);
            }
        }
    }

    fn add_type(&mut self, name: &str) {
        let mut pending = vec![name];
        while let Some(name) = pending.pop() {
            if self.schema.types.contains_key(name) {
                continue;
            }
            let Some(def) = self.source.types.get(name) else {
                continue;
            };
            let mut ty = TypeDefinition::new(def.kind);
            ty.extension = def.extension;
            ty.interface_object = def.interface_object;
            ty.shareable = def.shareable;
            ty.implements.clone_from(&def.implements);
            ty.enum_values.clone_from(&def.enum_values);
            if def.interface_object {
                ty.keys.clone_from(&def.keys);
                for key in &mut ty.keys {
                    key.resolvable = false;
                }
            }
            if def.kind == TypeKind::InputObject {
                ty.fields.clone_from(&def.fields);
                pending.extend(def.fields.values().map(|field| split_type_ref(&field.ty).0));
            }
            self.schema.types.insert(name.into(), ty);
        }
    }

    fn add_output(&mut self, name: &str, shape: &OutputShape) -> Result<Coverage, String> {
        let mut coverage = Coverage {
            ty: name.into(),
            fields: BTreeMap::new(),
            members: BTreeMap::new(),
        };
        let source = self.source;
        let Some(def) = source.types.get(name) else {
            return Ok(coverage);
        };
        self.add_type(name);
        if !def.is_composite() {
            return Ok(coverage);
        }
        let mut items = Vec::new();
        output_items(shape, &mut items);
        if def.interface_object {
            self.metadata.interface_objects.insert(name.into());
        }
        let mut by_member = BTreeMap::<&str, Vec<OutputShape>>::new();
        if matches!(def.kind, TypeKind::Interface | TypeKind::Union) && !def.interface_object {
            for &item in &items {
                let OutputShape::Object(fields) = item else {
                    continue;
                };
                match fields.get("__typename") {
                    Some(typename) => {
                        let alternatives = match typename {
                            OutputShape::OneOf(items) => items.as_slice(),
                            other => std::slice::from_ref(other),
                        };
                        for alternative in alternatives {
                            let OutputShape::StringLiteral(member) = alternative else {
                                return Err(format!(
                                    "{name} output needs a statically known __typename"
                                ));
                            };
                            let valid = source.types.get(member).is_some_and(|ty| {
                                ty.kind == TypeKind::Object
                                    && if def.kind == TypeKind::Union {
                                        def.members.contains(member)
                                    } else {
                                        ty.implements.iter().any(|i| i == name)
                                    }
                            });
                            if !valid {
                                return Err(format!(
                                    "{member} is not a member of {name} in the connector subgraph"
                                ));
                            }
                            if !item.charge(&mut self.remaining, 0) {
                                return Err("abstract output exceeds the shape limit".into());
                            }
                            by_member.entry(member).or_default().push(item.clone());
                        }
                    }
                    None if def.kind == TypeKind::Interface => {
                        let stub = OutputShape::Object(
                            def.fields
                                .keys()
                                .filter_map(|field| {
                                    fields
                                        .get(field)
                                        .map(|shape| (field.clone(), shape.clone()))
                                })
                                .collect(),
                        );
                        for member in source.implementers(name) {
                            if !stub.charge(&mut self.remaining, 0) {
                                return Err("abstract output exceeds the shape limit".into());
                            }
                            by_member.entry(member).or_default().push(stub.clone());
                        }
                    }
                    None => {}
                }
            }
        }
        let mut fields = BTreeMap::new();
        for field in def.fields.keys() {
            let mut shapes = Vec::new();
            // an opaque value can supply a named scalar field, but cannot establish child fields
            if !items.is_empty()
                && items.iter().all(|item| {
                    if let OutputShape::Object(named) = item {
                        if let Some(shape) = named
                            .get(field)
                            .filter(|shape| **shape != OutputShape::Missing)
                        {
                            shapes.push(shape.clone());
                            return true;
                        }
                    }
                    false
                })
            {
                fields.insert(field.clone(), shapes);
            }
        }
        let first = self.outputs.insert(name.into());
        let ty = self.schema.types.get_mut(name).unwrap();
        for (name, field) in &mut ty.fields {
            field.external |= !fields.contains_key(name);
        }
        for field in fields.keys() {
            ty.fields
                .entry(field.clone())
                .or_insert_with(|| def.fields[field].synthetic(!first));
        }
        for (field, shapes) in fields {
            for arg in def.fields[&field].arguments.values() {
                self.add_type(split_type_ref(&arg.ty).0);
            }
            let target = split_type_ref(&def.fields[&field].ty).0;
            let children = self.add_output(target, &OutputShape::OneOf(shapes))?;
            coverage.fields.insert(field, children);
        }
        for (member, shapes) in by_member {
            if def.kind == TypeKind::Union {
                self.schema
                    .types
                    .get_mut(name)
                    .unwrap()
                    .members
                    .insert(member.into());
            }
            let children = self.add_output(member, &OutputShape::OneOf(shapes))?;
            coverage.members.insert(member.into(), children);
        }
        if !def.interface_object {
            for interface in &def.implements {
                self.add_type(interface);
            }
        }
        Ok(coverage)
    }

    fn add_key_fields(&mut self, ty: &str, fields: &FieldSet) -> Result<(), String> {
        self.add_type(ty);
        for (name, children) in &fields.0 {
            if name == "__typename" && children.0.is_empty() {
                continue;
            }
            let field = self.source.lookup_field(ty, name)?;
            let target = split_type_ref(&field.ty).0;
            let composite = self
                .source
                .types
                .get(target)
                .is_some_and(TypeDefinition::is_composite);
            if composite == children.0.is_empty() {
                return Err(format!("cannot derive a complete key path for {ty}.{name}"));
            }
            self.schema
                .types
                .get_mut(ty)
                .unwrap()
                .fields
                .entry(name.clone())
                .or_insert_with(|| field.synthetic(true));
            self.add_key_fields(target, children)?;
        }
        Ok(())
    }
}

impl Connector {
    pub(crate) fn entity_entry<'a>(
        &'a self,
        schema: &'a SubgraphSchema,
        paths: impl Iterator<Item = VariablePath>,
    ) -> Option<(&'a str, &'static str, BTreeSet<VariablePath>)> {
        let parent = self.position.type_name.as_str();
        let (entry, mut variable) = match &self.position.field_name {
            Some(name) if self.entity => {
                let field = schema.lookup_field(parent, name).ok()?;
                (split_type_ref(&field.ty).0, "args")
            }
            Some(_)
                if [&schema.query, &schema.mutation, &schema.subscription]
                    .into_iter()
                    .any(|root| root.as_deref() == Some(parent)) =>
            {
                return None
            }
            _ => (parent, "this"),
        };
        let mut required = BTreeSet::new();
        for path in paths {
            if self.position.field_name.is_none() && path.variable == "batch" && variable != "batch"
            {
                variable = "batch";
                required.clear();
            }
            if path.variable == variable {
                required.insert(path);
            }
        }
        Some((entry, variable, required))
    }
}

pub(crate) fn output_items<'a>(shape: &'a OutputShape, items: &mut Vec<&'a OutputShape>) {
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

impl SubgraphSchema {
    pub(crate) fn kind(&self, name: &str) -> Option<TypeKind> {
        match name {
            "String" | "Boolean" | "Int" | "Float" | "ID" => Some(TypeKind::Scalar),
            _ => self.types.get(name).map(|ty| ty.kind),
        }
    }

    pub(crate) fn concrete_types<'a>(&'a self, name: &'a str) -> Vec<&'a str> {
        match self.types.get(name) {
            Some(ty) if ty.kind == TypeKind::Union => {
                ty.members.iter().map(String::as_str).collect()
            }
            Some(ty) if ty.kind == TypeKind::Interface => self.implementers(name).collect(),
            Some(ty) if ty.kind == TypeKind::Object => vec![name],
            _ => Vec::new(),
        }
    }

    pub(crate) fn lookup_field(&self, ty: &str, field: &str) -> Result<&Field, String> {
        self.types
            .get(ty)
            .filter(|def| matches!(def.kind, TypeKind::Object | TypeKind::Interface))
            .and_then(|def| def.fields.get(field))
            .ok_or_else(|| format!("unknown field {ty}.{field}"))
    }

    fn implementers<'a>(&'a self, interface: &'a str) -> impl Iterator<Item = &'a str> {
        let is_interface = self
            .types
            .get(interface)
            .is_some_and(|ty| ty.kind == TypeKind::Interface && !ty.interface_object);
        self.types.iter().filter_map(move |(name, ty)| {
            (is_interface
                && ty.kind == TypeKind::Object
                && ty.implements.iter().any(|i| i == interface))
            .then_some(name.as_str())
        })
    }
}

impl Field {
    fn synthetic(&self, external: bool) -> Self {
        // connector input dependencies are encoded in its entry key, and output coverage comes from the mapping
        Self {
            external,
            requires: None,
            provides: None,
            ..self.clone()
        }
    }
}

impl TypeDefinition {
    pub(crate) fn is_composite(&self) -> bool {
        matches!(
            self.kind,
            TypeKind::Object | TypeKind::Interface | TypeKind::Union
        )
    }
}

#[derive(Default)]
pub(crate) struct FieldSet(pub(crate) BTreeMap<String, FieldSet>);

impl FieldSet {
    pub(crate) fn from_paths<'a>(
        paths: impl Iterator<Item = &'a VariablePath>,
    ) -> Result<Self, String> {
        let mut fields = Self::default();
        for path in paths {
            if path.path.is_empty() {
                return Err(format!(
                    "cannot derive an entity key from the whole ${} variable",
                    path.variable
                ));
            }
            if path.path.len() > crate::mapping::MAX_DEPTH {
                return Err("entity key path exceeds the depth limit".into());
            }
            fields.insert(&path.path);
        }
        Ok(fields)
    }

    pub(crate) fn extend_selection(
        &mut self,
        input: &mut &str,
        depth: usize,
    ) -> Result<(), String> {
        fn skip_ignored(mut text: &str) -> &str {
            loop {
                text = text.trim_start_matches([' ', '\t', '\r', '\n', ',', '\u{feff}']);
                if !text.starts_with('#') {
                    return text;
                }
                text = text.split_once(['\r', '\n']).map_or("", |(_, rest)| rest);
            }
        }

        fn take_name(input: &str) -> Result<(&str, &str), String> {
            if !matches!(
                input.as_bytes().first(),
                Some(b'a'..=b'z' | b'A'..=b'Z' | b'_')
            ) {
                return Err("invalid requires: expected field name".into());
            }
            let len = input
                .bytes()
                .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == b'_')
                .count();
            Ok(input.split_at(len))
        }

        if depth >= 50 {
            return Err("invalid requires: recursion limit exceeded".into());
        }
        let mut selected = false;
        loop {
            *input = skip_ignored(input);
            if input.is_empty() && depth == 0 && selected {
                return Ok(());
            }
            if let Some(rest) = input.strip_prefix('}') {
                if depth == 0 {
                    return Err("invalid connector requirements".into());
                }
                if !selected {
                    return Err("invalid requires: empty selection".into());
                }
                *input = rest;
                return Ok(());
            }
            if input.starts_with("...") {
                return Err("connector requirements must select fields".into());
            }
            let (name, rest) = take_name(input)?;
            *input = skip_ignored(rest);
            if input.starts_with([':', '(', '@']) {
                let field = match input.strip_prefix(':') {
                    Some(rest) => take_name(skip_ignored(rest))?.0,
                    None => name,
                };
                return Err(format!("unsupported connector requirement on {field}"));
            }
            selected = true;
            let children = self.0.entry(name.into()).or_default();
            if let Some(rest) = input.strip_prefix('{') {
                *input = rest;
                children.extend_selection(input, depth + 1)?;
            }
        }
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
