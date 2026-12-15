use std::collections::{BTreeMap, BTreeSet};

use crate::{
    mapping::{OutputShape, Selection, StringTemplate, VariablePath},
    schema::{split_type_ref, TypeKind, TypeWrapper},
    ConnectVersion, Connector, Diagnostic, Errors, Header, HeaderValue, Source, SubgraphSchema,
};
use OutputShape::*;

pub(super) struct Context<'a> {
    pub schema: &'a SubgraphSchema,
    pub connector: Option<&'a Connector>,
}

impl Context<'_> {
    pub fn source(&self, source: &Source, errors: &mut Vec<Diagnostic>) {
        let http = &source.http;
        self.template("http.baseURL", &http.base_url, errors);
        self.properties(&http.path, &http.query_params, &http.headers, errors);
        self.response(&source.errors, &source.is_success, errors);
    }

    pub fn connect(
        &self,
        connector: &Connector,
        source: Option<&Source>,
        errors: &mut Vec<Diagnostic>,
    ) -> Result<(), Diagnostic> {
        let paths = connector.selection.selection_inputs();
        let http = connector.http.as_ref();
        let error_mappings = connector
            .errors
            .iter()
            .flat_map(|e| e.message.iter().chain(&e.extensions));
        let variables: BTreeSet<_> = connector
            .request_selections(source.map(|s| &s.http), true)
            .chain(error_mappings)
            .flat_map(Selection::variable_paths)
            .map(|p| p.variable)
            .collect();
        if variables.contains("batch") && variables.contains("this") {
            errors.push(Diagnostic::new(
                "CONNECT_BATCH_AND_THIS",
                "",
                "use either $batch or $this, not both",
            ));
        }
        if let Some(http) = http {
            if let Some(body) = &http.body {
                errors.extend(self.expression("http.body", body).err());
            }
            self.template(
                &format!("http.{}", http::Method::from(http.method)),
                &http.url,
                errors,
            );
            self.properties(&http.path, &http.query_params, &http.headers, errors);
        } else {
            for name in ["", "status", "response"] {
                if paths.iter().any(|p| p.variable == name) {
                    let data = if name.is_empty() {
                        "the response body".to_owned()
                    } else {
                        format!("${name}")
                    };
                    errors.push(Diagnostic::new(
                        "REQUESTLESS_SELECTION_USES_REQUEST_DATA",
                        "selection",
                        format!("cannot read {data} without http"),
                    ));
                }
            }
        }
        self.response(&connector.errors, &connector.is_success, errors);
        for path in paths {
            self.variable(
                &path,
                "selection",
                "INVALID_SELECTION",
                false,
                &mut BTreeMap::new(),
            )?;
        }
        Ok(())
    }

    fn template(&self, argument: &str, template: &StringTemplate, errors: &mut Vec<Diagnostic>) {
        for (offset, selection) in template.expressions_with_offsets() {
            if let Err(mut error) = self.expression(argument, selection) {
                error.offset = Some(offset);
                errors.push(error);
            }
        }
    }

    fn properties(
        &self,
        path: &Option<Selection>,
        query: &Option<Selection>,
        headers: &[Header],
        errors: &mut Vec<Diagnostic>,
    ) {
        for (argument, selection) in [("http.path", path), ("http.queryParams", query)] {
            if let Some(selection) = selection {
                errors.extend(self.expression(argument, selection).err());
            }
        }
        for (index, header) in headers.iter().enumerate() {
            if let HeaderValue::Value(value) = &header.value {
                self.template(&format!("http.headers[{index}].value"), value, errors);
            }
        }
    }

    fn response(
        &self,
        mappings: &Option<Errors>,
        success: &Option<Selection>,
        errors: &mut Vec<Diagnostic>,
    ) {
        if let Some(mappings) = mappings {
            if let Some(message) = &mappings.message {
                errors.extend(self.expression("errors.message", message).err());
            }
            if let Some(extensions) = &mappings.extensions {
                errors.extend(self.expression("errors.extensions", extensions).err());
            }
        }
        if let Some(success) = success {
            errors.extend(self.expression("isSuccess", success).err());
        }
    }

    fn expression(&self, argument: &str, selection: &Selection) -> Result<(), Diagnostic> {
        let (code, expected) = match argument {
            "http.body" => ("INVALID_BODY", "a mapping"),
            "http.path" => ("INVALID_URL_PROPERTY", "an array of scalars"),
            "http.queryParams" => ("INVALID_URL_PROPERTY", "an object"),
            "errors.message" => ("INVALID_ERRORS_MESSAGE", "a string"),
            "errors.extensions" => ("INVALID_ERRORS_MESSAGE", "an object"),
            "isSuccess" => ("INVALID_IS_SUCCESS", "a boolean"),
            _ if argument.starts_with("http.headers") => ("INVALID_HEADER", "a scalar"),
            _ => ("INVALID_URL", "a scalar"),
        };
        let early = matches!(
            self.schema.version,
            ConnectVersion::V0_1 | ConnectVersion::V0_2
        );
        let paths = selection
            .expression_inputs(early)
            .map_err(|reason| Diagnostic::new(code, argument, reason))?;
        let mut inputs = BTreeMap::new();
        for (path, indexed) in paths {
            self.variable(&path, argument, code, indexed, &mut inputs)?;
        }
        if selection.is_empty()
            || !compatible(
                argument,
                &selection.shape_with_variables(inputs.into_iter().collect(), early),
            )
        {
            return Err(Diagnostic::new(
                code,
                argument,
                format!("expected {expected}"),
            ));
        }
        Ok(())
    }

    fn variable(
        &self,
        path: &VariablePath,
        argument: &str,
        code: &'static str,
        indexed: bool,
        inputs: &mut BTreeMap<String, OutputShape>,
    ) -> Result<(), Diagnostic> {
        let name = path.variable.as_str();
        let selection = argument == "selection";
        let response = selection || !argument.starts_with("http.");
        let position = self.connector.map(|c| &c.position);
        let parent = position.map(|p| p.type_name.as_str());
        let field = position.and_then(|p| p.field_name.as_deref());
        let root = parent.is_some()
            && (parent == self.schema.query.as_deref()
                || parent == self.schema.mutation.as_deref());
        let allowed = match name {
            "config" | "env" => true,
            _ if argument == "http.baseURL" => false,
            "" | "response" | "status" => response,
            "context" | "request" => true,
            "args" => selection || field.is_some(),
            "this" => selection || (position.is_some() && !root),
            "batch" => !selection && position.is_some() && field.is_none(),
            _ => false,
        };
        if !allowed {
            let reason = if name.is_empty() {
                "the response body is unavailable in a request".into()
            } else {
                format!("${name} is not available here")
            };
            return Err(Diagnostic::new(code, argument, reason));
        }
        if selection && (field.is_none() || !matches!(name, "args" | "this")) {
            return Ok(());
        }
        let shape = inputs.entry(name.to_owned()).or_insert_with(|| match name {
            "status" => Integer,
            "args" | "this" | "request" | "response" | "env" => Object(Default::default()),
            "batch" => Array(Box::new(Object(Default::default()))),
            _ => Unknown,
        });
        let mut current = shape;
        let mut ty = parent.unwrap_or_default();
        let mut depth = 0;
        for (index, key) in path.path.iter().enumerate() {
            while let Array(_) | OneOf(_) = current {
                current = match current {
                    Array(item) => item,
                    OneOf(alternatives) => &mut alternatives[0],
                    _ => unreachable!(),
                };
            }
            if *current == Unknown && !selection {
                return Ok(());
            }
            let invalid = || {
                Diagnostic::new(
                    if selection { "UNDEFINED_FIELD" } else { code },
                    argument,
                    format!("${name} has no field {key:?} at this path"),
                )
            };
            let Object(fields) = current else {
                return Err(invalid());
            };
            let next = match name {
                "request" | "response" if index == 0 && key == "headers" => {
                    Object(Default::default())
                }
                "request" | "response" if index == 1 => Array(Box::new(Text)),
                "env" if index == 0 => OneOf(vec![Text, Missing]),
                "args" | "this" | "batch" => {
                    let def = self.schema.types.get(ty).ok_or_else(invalid)?;
                    let reference = if name == "args" && index == 0 {
                        &def.fields
                            .get(field.unwrap_or_default())
                            .and_then(|f| f.arguments.get(key))
                            .ok_or_else(|| {
                                Diagnostic::new(
                                    if selection {
                                        "UNDEFINED_ARGUMENT"
                                    } else {
                                        code
                                    },
                                    argument,
                                    format!("unknown argument {key:?}"),
                                )
                            })?
                            .ty
                    } else {
                        if def.kind == TypeKind::Union {
                            if !selection {
                                return Ok(());
                            }
                            return Err(Diagnostic::new(
                                "UNSUPPORTED_VARIABLE_TYPE",
                                argument,
                                format!("cannot select fields on union {ty} through ${name}"),
                            ));
                        }
                        &def.fields.get(key).ok_or_else(invalid)?.ty
                    };
                    let (target, wrappers) = split_type_ref(reference);
                    depth += 1 + wrappers.count();
                    if depth > crate::mapping::MAX_DEPTH {
                        return Err(Diagnostic::new(
                            code,
                            argument,
                            "input path exceeds the depth limit",
                        ));
                    }
                    ty = target;
                    self.type_shape(reference)
                }
                _ => return Err(invalid()),
            };
            current = fields.entry(key.clone()).or_insert(next);
        }
        if indexed {
            let target = match current {
                OneOf(items) => &items[0],
                other => &*other,
            };
            if !matches!(target, Array(_) | Text | Unknown) {
                return Err(Diagnostic::new(
                    code,
                    argument,
                    "->first expects an array or a string",
                ));
            }
        }
        Ok(())
    }

    fn type_shape(&self, reference: &str) -> OutputShape {
        let (name, wrappers) = split_type_ref(reference);
        let mut shape = match name {
            "Int" => Integer,
            "Float" => Number,
            "Boolean" => Boolean,
            "String" | "ID" => Text,
            _ => match self.schema.types.get(name).map(|t| t.kind) {
                Some(TypeKind::Scalar) | None => Unknown,
                Some(TypeKind::Enum) => Text,
                _ => Object(Default::default()),
            },
        };
        let mut nullable = true;
        for wrapper in wrappers.collect::<Vec<_>>().into_iter().rev() {
            match wrapper {
                TypeWrapper::NonNull => nullable = false,
                TypeWrapper::List => {
                    if nullable {
                        shape = OneOf(vec![shape, Null]);
                    }
                    shape = Array(Box::new(shape));
                    nullable = true;
                }
            }
        }
        if nullable {
            OneOf(vec![shape, Null])
        } else {
            shape
        }
    }
}

fn compatible(argument: &str, shape: &OutputShape) -> bool {
    match shape {
        Unknown => argument != "segment",
        OneOf(options) => options.iter().all(|item| compatible(argument, item)),
        _ => match argument {
            "http.body" => true,
            "http.path" => matches!(shape, Array(item) if compatible("segment", item)),
            "segment" => matches!(shape, Boolean | Integer | Number | Text | StringLiteral(_)),
            "errors.extensions" | "http.queryParams" => matches!(shape, Object(_)),
            "errors.message" => matches!(shape, Text | StringLiteral(_)),
            "isSuccess" => *shape == Boolean,
            _ => !matches!(shape, Object(_) | Array(_)),
        },
    }
}
