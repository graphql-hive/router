use std::collections::{BTreeSet, HashSet};

use super::Location;
use crate::{
    expand::{output_items, FieldSet},
    mapping::{OutputShape, Selection},
    schema::{split_type_ref, TypeKind},
    ConnectVersion, Connector, Diagnostic, SubgraphSchema,
};

pub(super) fn check(
    schema: &SubgraphSchema,
    imports: &[String],
    connectors: &[Connector],
    seen: Vec<(String, String)>,
) -> Vec<Diagnostic> {
    let mut errors = Vec::new();
    for (name, ty) in &schema.types {
        if schema.subscription.as_ref() == Some(name) {
            errors.push(
                Diagnostic::new(
                    "SUBSCRIPTION_IN_CONNECTORS",
                    "",
                    "connector subgraphs cannot have subscriptions",
                )
                .at(Location::Type(name.clone())),
            );
        } else if schema.version != ConnectVersion::V0_4
            && matches!(ty.kind, TypeKind::Union | TypeKind::Interface)
        {
            errors.push(
                Diagnostic::new(
                    "CONNECTORS_UNSUPPORTED_ABSTRACT_TYPE",
                    "",
                    "abstract types require Connect v0.4",
                )
                .at(Location::Type(name.clone())),
            );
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
            let mut fields = FieldSet::default();
            // federation validates the syntax of the declared key
            if fields.extend_selection(&mut key.fields.as_str(), 0).is_ok() {
                fields.mark_seen(schema, name, &mut seen);
                keys.push((name, index, fields));
            }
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
        let parent = &connector.position.type_name;
        let field = connector.position.field_name.as_ref();
        let explicit = field.is_some() && connector.entity;
        if !explicit && [schema.query.as_ref(), schema.mutation.as_ref()].contains(&Some(parent)) {
            continue;
        }
        let entry = match field {
            Some(name) if explicit => split_type_ref(&schema.types[parent].fields[name].ty).0,
            _ => parent,
        };
        let paths: BTreeSet<_> = connector
            .request_selections(None, false)
            .flat_map(Selection::variable_paths)
            .collect();
        let batch = field.is_none() && paths.iter().any(|p| p.variable == "batch");
        let variable = if explicit {
            "args"
        } else if batch {
            "batch"
        } else {
            "this"
        };
        let mut required = paths
            .iter()
            .filter(|path| path.variable == variable)
            .peekable();
        if required.peek().is_none() {
            continue;
        }
        let location = Location::Connector(index, connector.position.clone());
        let shape = connector.selection.output_shape();
        if batch {
            let mut missing = BTreeSet::new();
            'paths: for path in required.clone() {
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
        let Some(derived) = FieldSet::from_paths(required)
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
                if let Some(OutputShape::StringLiteral(name)) = fields.get("__typename") {
                    names.insert(name);
                }
            }
        }
        keys.retain(|(name, _, fields)| !names.contains(name.as_str()) || !derived.covers(fields));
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
            if let Some(field) = schema.types.get(parent).and_then(|ty| ty.fields.get(name)) {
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
            let Some(field) = schema.types.get(parent).and_then(|ty| ty.fields.get(name)) else {
                return false;
            };
            let ty = split_type_ref(&field.ty).0;
            let composite = matches!(
                schema.kind(ty),
                Some(TypeKind::Object | TypeKind::Interface | TypeKind::Union)
            );
            composite != children.0.is_empty() && children.valid_key(schema, ty)
        })
    }

    fn covers(&self, key: &FieldSet) -> bool {
        key.0
            .iter()
            .all(|(name, nested)| self.0.get(name).is_some_and(|fields| fields.covers(nested)))
    }
}
