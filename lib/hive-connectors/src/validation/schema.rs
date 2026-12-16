use std::collections::{BTreeSet, HashMap, HashSet};

use super::Location;
use crate::{
    expand::{output_items, FieldSet},
    mapping::{OutputShape, Selection},
    schema::{split_type_ref, Field, TypeKind},
    ConnectVersion, Connector, Diagnostic, SubgraphSchema,
};

impl SubgraphSchema {
    fn check_type_version(&self, name: &str) -> Result<(), Diagnostic> {
        if self.version != ConnectVersion::V0_4
            && matches!(self.kind(name), Some(TypeKind::Union | TypeKind::Interface))
        {
            return Err(Diagnostic::new(
                "CONNECTORS_UNSUPPORTED_ABSTRACT_TYPE",
                "",
                format!("abstract type {name} requires Connect v0.4"),
            ));
        }
        Ok(())
    }

    pub(crate) fn connector_field(&self, parent: &str, name: &str) -> Result<&Field, Diagnostic> {
        let field = self.lookup_field(parent, name).map_err(|_| {
            Diagnostic::new(
                "GRAPHQL_ERROR",
                "",
                format!(
                    "connector subgraph {} does not declare field {parent}.{name}",
                    self.name
                ),
            )
        })?;
        self.check_type_version(split_type_ref(&field.ty).0)?;
        Ok(field)
    }
}

pub(super) fn check(
    schema: &SubgraphSchema,
    imports: &[String],
    key_names: &HashMap<String, Vec<String>>,
    connectors: &[Connector],
    seen: Vec<(String, String)>,
) -> Vec<Diagnostic> {
    let mut errors = Vec::new();
    for name in schema.types.keys() {
        if schema.subscription.as_ref() == Some(name) {
            errors.push(
                Diagnostic::new(
                    "SUBSCRIPTION_IN_CONNECTORS",
                    "",
                    "connector subgraphs cannot have subscriptions",
                )
                .at(Location::Type(name.clone())),
            );
        } else if let Err(error) = schema.check_type_version(name) {
            errors.push(error.at(Location::Type(name.clone())));
        }
    }
    for (index, name) in imports.iter().enumerate() {
        let name = name.strip_prefix('@').unwrap_or(name);
        if matches!(name, "context" | "fromContext") {
            errors.push(
                Diagnostic::new(
                    "CONNECTORS_UNSUPPORTED_FEDERATION_DIRECTIVE",
                    "import",
                    format!("@{name} cannot be imported in a connector subgraph"),
                )
                .at(Location::FederationImport(index)),
            );
        }
    }
    if !errors.is_empty() {
        return errors;
    }

    let mut seen: HashSet<_> = seen.into_iter().collect();
    let mut keys = Vec::new();
    for (name, ty) in &schema.types {
        if ty.kind != TypeKind::Object {
            continue;
        }
        for (index, key) in ty.keys.iter().enumerate().filter(|(_, k)| k.resolvable) {
            if key_names
                .get(name)
                .and_then(|names| names.get(index))
                .is_some_and(|spelling| !matches!(spelling.as_str(), "key" | "@key"))
            {
                continue;
            }
            let mut fields = FieldSet::default();
            // federation validates the syntax of the declared key
            let text = key.fields.trim();
            let mut input = text
                .strip_prefix('{')
                .and_then(|s| s.strip_suffix('}'))
                .unwrap_or(text);
            let parsed = fields.extend_selection(&mut input, 0).is_ok();
            fields.mark_seen(schema, name, &mut seen);
            keys.push((name, index, parsed.then_some(fields)));
        }
    }
    for (name, ty) in &schema.types {
        if ty.kind != TypeKind::Object {
            continue;
        }
        for (field, definition) in &ty.fields {
            if !definition.external && !seen.contains(&(name.clone(), field.clone())) {
                errors.push(
                    Diagnostic::new(
                        "CONNECTORS_UNRESOLVED_FIELD",
                        "",
                        "no @connect directive or selection resolves this field",
                    )
                    .at(Location::Field(name.clone(), field.clone())),
                );
            }
        }
    }

    let before_keys = errors.len();
    for (index, connector) in connectors.iter().enumerate() {
        let paths = connector
            .request_selections(None, false)
            .flat_map(Selection::selection_inputs);
        let Some((entry, variable, required)) = connector.entity_entry(schema, paths) else {
            continue;
        };
        if required.is_empty() {
            continue;
        }
        let location = Location::Connector(index, connector.position.clone());
        let shape = connector.selection.output_shape();
        if variable == "batch" {
            let mut missing = BTreeSet::new();
            'paths: for path in &required {
                let mut output = &shape;
                for name in &path.path {
                    let OutputShape::Object(fields) = output else {
                        errors.push(
                            Diagnostic::new(
                                "CONNECTORS_UNRESOLVED_FIELD",
                                "selection",
                                format!("cannot locate batch key {name} in a non-object output"),
                            )
                            .at(location.clone()),
                        );
                        break 'paths;
                    };
                    let Some(child) = fields.get(name) else {
                        missing.insert(name);
                        continue 'paths;
                    };
                    output = child;
                }
                if connector.selection.maps_from_variable(&path.path) {
                    errors.push(
                        Diagnostic::new(
                            "CONNECTORS_NON_ROOT_BATCH_KEY",
                            "selection",
                            format!(
                                "batch key {} must come from the response body",
                                path.path.join(".")
                            ),
                        )
                        .at(location.clone()),
                    );
                    break;
                }
            }
            for name in missing {
                errors.push(
                    Diagnostic::new(
                        "CONNECTORS_BATCH_KEY_NOT_IN_SELECTION",
                        "selection",
                        format!("batch key field {name} is missing from the result"),
                    )
                    .at(location.clone()),
                );
            }
        }
        let Some(derived) = FieldSet::from_paths(required.iter())
            .ok()
            .filter(|fields| fields.valid_key(schema, entry))
        else {
            errors.push(
                Diagnostic::new(
                    "CONNECTORS_CANNOT_RESOLVE_KEY",
                    "",
                    format!("${variable} does not identify a complete key on {entry}"),
                )
                .at(location),
            );
            continue;
        };
        let mut items = Vec::new();
        output_items(&shape, &mut items);
        let mut names = HashSet::from([entry]);
        for item in items {
            if let OutputShape::Object(fields) = item {
                if let Some(typename) = fields.get("__typename") {
                    let mut alternatives = Vec::new();
                    output_items(typename, &mut alternatives);
                    for alternative in alternatives {
                        if let OutputShape::StringLiteral(name) = alternative {
                            names.insert(name);
                        }
                    }
                }
            }
        }
        keys.retain(|(name, _, fields)| {
            !names.contains(name.as_str())
                || !fields.as_ref().is_some_and(|key| derived.covers(key))
        });
    }
    if errors.len() == before_keys {
        for (name, index, _) in keys {
            let fields = &schema.types[name].keys[index].fields;
            errors.push(
                Diagnostic::new(
                    "MISSING_ENTITY_CONNECTOR",
                    "fields",
                    format!("no connector resolves the key {fields:?}"),
                )
                .at(Location::Key(name.clone(), index)),
            );
        }
    }
    errors
}

impl FieldSet {
    fn mark_seen(
        &self,
        schema: &SubgraphSchema,
        parent: &str,
        seen: &mut HashSet<(String, String)>,
    ) {
        for (name, children) in &self.0 {
            if let Ok(field) = schema.lookup_field(parent, name) {
                seen.insert((parent.into(), name.clone()));
                children.mark_seen(schema, split_type_ref(&field.ty).0, seen);
            }
        }
    }

    fn valid_key(&self, schema: &SubgraphSchema, parent: &str) -> bool {
        self.0.iter().all(|(name, children)| {
            if name == "__typename" {
                return children.0.is_empty();
            }
            let Ok(field) = schema.lookup_field(parent, name) else {
                return false;
            };
            if field
                .arguments
                .values()
                .any(|arg| arg.ty.trim_end().ends_with('!') && arg.default_value.is_none())
            {
                return false;
            }
            let ty = split_type_ref(&field.ty).0;
            let composite = schema.types.get(ty).is_some_and(|ty| ty.is_composite());
            composite != children.0.is_empty() && children.valid_key(schema, ty)
        })
    }

    fn covers(&self, key: &FieldSet) -> bool {
        key.0
            .iter()
            .all(|(name, nested)| self.0.get(name).is_some_and(|fields| fields.covers(nested)))
    }
}
