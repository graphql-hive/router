use crate::{
    mapping::OutputShape,
    schema::{split_type_ref, TypeKind},
    ConnectVersion, Connector, Diagnostic, SubgraphSchema,
};

impl SubgraphSchema {
    pub(super) fn selection(
        &self,
        connector: &Connector,
        seen: &mut Vec<(String, String)>,
    ) -> Result<(), Diagnostic> {
        let parent = connector.position.type_name.as_str();
        let mut path = vec![parent];
        let field = connector.position.field_name.as_deref();
        let output = if let Some(name) = field {
            let definition = self
                .lookup_field(parent, name)
                .map_err(|reason| Diagnostic::new("GRAPHQL_ERROR", "", reason))?;
            seen.push((parent.into(), name.into()));
            split_type_ref(&definition.ty).0
        } else {
            if !connector.selection.has_group() {
                return Ok(());
            }
            if self.kind(parent) != Some(TypeKind::Object) {
                return Err(Diagnostic::new(
                    "GRAPHQL_ERROR",
                    "",
                    "type connectors require an object type",
                ));
            }
            parent
        };
        let members = self.concrete_types(output);
        if members.is_empty() {
            return Ok(());
        }
        let shape = if self.version == ConnectVersion::V0_4 {
            let (shape, invalid_method) =
                connector.selection.shape_with_variables(Vec::new(), false);
            if let Some(name) = invalid_method {
                return Err(Diagnostic::new(
                    "INVALID_SELECTION",
                    "selection",
                    format!("invalid arguments for ->{name}"),
                ));
            }
            shape
        } else {
            connector.selection.legacy_shape()
        };
        for member in members {
            if self.version != ConnectVersion::V0_4 && output != member {
                continue;
            }
            self.walk_selection(member, &shape, &mut path, seen)?;
        }
        if field.is_some() && parent == output {
            return Err(Diagnostic::new(
                "CIRCULAR_REFERENCE",
                "selection",
                format!("connector returns its own parent type {parent}"),
            ));
        }
        Ok(())
    }

    fn walk_selection<'a>(
        &'a self,
        parent: &'a str,
        shape: &OutputShape,
        path: &mut Vec<&'a str>,
        seen: &mut Vec<(String, String)>,
    ) -> Result<(), Diagnostic> {
        use OutputShape::*;
        fn has_object(shape: &OutputShape) -> bool {
            match shape {
                Object(_) => true,
                Array(item) => has_object(item),
                OneOf(choices) => choices.iter().any(has_object),
                _ => false,
            }
        }
        if let Array(item) = shape {
            return self.walk_selection(parent, item, path, seen);
        }
        if let OneOf(choices) = shape {
            let mut matched = false;
            let mut failed = false;
            for choice in choices {
                let start = seen.len();
                let depth = path.len();
                if self.walk_selection(parent, choice, path, seen).is_ok() {
                    matched |= seen.len() > start;
                } else {
                    failed = true;
                    seen.truncate(start);
                    path.truncate(depth);
                }
            }
            return if matched || !failed {
                Ok(())
            } else {
                Err(Diagnostic::new(
                    "GRAPHQL_ERROR",
                    "selection",
                    format!("no selection alternative matches {parent}"),
                ))
            };
        }
        let Object(fields) = shape else { return Ok(()) };
        let legacy = self.version != ConnectVersion::V0_4;
        path.push(parent);
        for (name, child) in fields {
            if name == "__typename" {
                continue;
            }
            let problem = |code, message: &str| {
                Diagnostic::new(code, "selection", format!("{parent}.{name} {message}"))
            };
            let field = self
                .lookup_field(parent, name)
                .map_err(|_| problem("SELECTED_FIELD_NOT_FOUND", "is not declared"))?;
            let target = split_type_ref(&field.ty).0;
            let group = has_object(child);
            let object = self.kind(target) == Some(TypeKind::Object);
            if (!legacy || (group && field.arguments.is_empty())) && path.contains(&target) {
                return Err(problem(
                    "CIRCULAR_REFERENCE",
                    "returns a type already selected on this path",
                ));
            }
            if !field.arguments.is_empty() {
                return Err(problem(
                    "CONNECTORS_FIELD_WITH_ARGUMENTS",
                    "has arguments and must have its own connector",
                ));
            }
            seen.push((parent.into(), name.clone()));
            if group && !object {
                return Err(problem(
                    "GROUP_SELECTION_IS_NOT_OBJECT",
                    "is not an object and cannot have a group selection",
                ));
            }
            if object && !group && legacy {
                return Err(problem(
                    "GROUP_SELECTION_REQUIRED_FOR_OBJECT",
                    "is an object and requires a group selection",
                ));
            }
            if group {
                self.walk_selection(target, child, path, seen)?;
            }
        }
        path.pop();
        Ok(())
    }
}
