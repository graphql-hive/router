use std::collections::HashSet;

use crate::{
    schema::{split_type_ref, TypeKind},
    Connector, Diagnostic, SubgraphSchema,
};

impl SubgraphSchema {
    pub(super) fn kind(&self, name: &str) -> Option<TypeKind> {
        match name {
            "String" | "Boolean" | "Int" | "Float" | "ID" => Some(TypeKind::Scalar),
            _ => self.types.get(name).map(|ty| ty.kind),
        }
    }

    pub(super) fn concrete_types<'a>(&'a self, name: &'a str) -> Vec<&'a str> {
        match self.types.get(name) {
            Some(ty) if ty.kind == TypeKind::Union => {
                ty.members.iter().map(String::as_str).collect()
            }
            Some(ty) if ty.kind == TypeKind::Interface => self.implementers(name).collect(),
            Some(ty) if ty.kind == TypeKind::Object => vec![name],
            _ => Vec::new(),
        }
    }

    pub(super) fn entity(
        &self,
        connector: &Connector,
        explicit_false: bool,
    ) -> Result<(), Diagnostic> {
        let position = &connector.position;
        let Some(name) = &position.field_name else {
            return if explicit_false {
                Err(Diagnostic::new(
                    "CONNECT_ON_TYPE_MUST_BE_ENTITY",
                    "entity",
                    "a type connector cannot set entity to false",
                ))
            } else {
                Ok(())
            };
        };
        if !connector.entity {
            return Ok(());
        }
        if self.query.as_ref() != Some(&position.type_name) {
            return Err(Diagnostic::new(
                "ENTITY_NOT_ON_ROOT_QUERY",
                "entity",
                "entity resolvers must be on query fields",
            ));
        }
        let field = self
            .types
            .get(&position.type_name)
            .and_then(|parent| parent.fields.get(name))
            .ok_or_else(|| Diagnostic::new("GRAPHQL_ERROR", "entity", "unknown query field"))?;
        let (output, mut wrappers) = split_type_ref(&field.ty);
        if wrappers.next().is_some()
            || !matches!(
                self.kind(output),
                Some(TypeKind::Object | TypeKind::Union | TypeKind::Interface)
            )
        {
            return Err(Diagnostic::new(
                "ENTITY_TYPE_INVALID",
                "entity",
                "expected a nullable, non-list composite return type",
            ));
        }
        let mismatch =
            |reason| Diagnostic::new("ENTITY_RESOLVER_ARGUMENT_MISMATCH", "entity", reason);
        if field.arguments.is_empty() {
            return Err(mismatch(
                "at least one entity argument is required".to_owned(),
            ));
        }
        let mut pending: Vec<_> = field
            .arguments
            .iter()
            .map(|(key, arg)| (output, key, split_type_ref(&arg.ty).0))
            .collect();
        let mut visited = HashSet::new();
        while let Some((parent, key, input)) = pending.pop() {
            let kind = self.kind(input).ok_or_else(|| {
                Diagnostic::new(
                    "MISSING_SCHEMA_TYPE",
                    "entity",
                    format!("unknown input type {input} for {key}"),
                )
            })?;
            let mut found = false;
            for member in self.concrete_types(parent) {
                let Some(target) = self.types.get(member).and_then(|ty| ty.fields.get(key)) else {
                    continue;
                };
                found = true;
                let output = split_type_ref(&target.ty).0;
                if kind == TypeKind::InputObject && self.kind(output) == Some(TypeKind::Object) {
                    if visited.insert((input, output)) {
                        pending.extend(
                            self.types[input]
                                .fields
                                .iter()
                                .map(|(key, field)| (output, key, split_type_ref(&field.ty).0)),
                        );
                    }
                } else if input != output {
                    return Err(mismatch(format!(
                        "{key}: {input} does not match {member}.{key}: {output}"
                    )));
                }
            }
            if !found {
                return Err(mismatch(format!(
                    "no field {parent}.{key} matches the input"
                )));
            }
        }
        Ok(())
    }
}
