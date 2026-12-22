use std::collections::HashMap;
use std::fmt;

use crate::pipeline::validation::fast::doc::{Doc, Ty, Value as DocValue};
use crate::query_planner::state::supergraph_state::TypeNode;
use sonic_rs::{JsonNumberTrait, Value, ValueRef};

use crate::executor::introspection::schema::{InputObjectInfo, SchemaMetadata};

/// How strictly variable values are checked
#[derive(Debug, Clone, Copy, Default)]
pub struct ValidationOptions {
    pub disable_int_value_range_validation: bool,
    /// Accept input object variables with fields their type doesn't define. Only used when
    /// coercing variable values, inline values are still checked by validation.
    pub disable_unknown_input_fields_validation: bool,
}

/// A request error raised while coercing an operation's variable values
/// (spec: "Coercing Variable Values"). Messages follow graphql-js.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum VariableCoercionError {
    #[error("Variable \"${name}\" has invalid value{path}: {reason}")]
    InvalidValue {
        name: String,
        path: ValuePath,
        reason: Box<InvalidValueReason>,
    },

    /// A hard-coded argument value the router turned into a variable, reported as the argument
    /// the client wrote, as the client never saw the variable.
    #[error("Argument \"{argument}\" has invalid value{path}: {reason}")]
    InvalidArgumentValue {
        argument: String,
        path: ValuePath,
        reason: Box<InvalidValueReason>,
    },

    #[error("Variable \"${name}\" has invalid default value{path}: {reason}")]
    InvalidDefaultValue {
        name: String,
        path: ValuePath,
        reason: Box<InvalidValueReason>,
    },
}

impl VariableCoercionError {
    /// Which value is wrong, for logs: the variable or argument, and the path inside it. The
    /// message itself can quote the value, which is user data.
    pub(crate) fn place(&self) -> String {
        match self {
            Self::InvalidValue { name, path, .. } => format!("variable \"${name}\"{path}"),
            Self::InvalidArgumentValue { argument, path, .. } => {
                format!("argument \"{argument}\"{path}")
            }
            Self::InvalidDefaultValue { name, path, .. } => {
                format!("default of variable \"${name}\"{path}")
            }
        }
    }
}

/// Why a value cannot be coerced to its expected type.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum InvalidValueReason {
    #[error("Expected a value of non-null type \"{type_name}\" to be provided.")]
    MissingNonNullValue { type_name: String },

    #[error("Expected value of non-null type \"{type_name}\" not to be null.")]
    UnexpectedNull { type_name: String },

    #[error("Value \"{value}\" does not exist in \"{type_name}\" enum.")]
    InvalidEnumValue { value: String, type_name: String },

    #[error("Enum \"{type_name}\" cannot represent non-string value: {value}.")]
    ExpectedEnumString { type_name: String, value: String },

    #[error("String cannot represent a non string value: {value}")]
    ExpectedString { value: String },

    #[error("ID cannot represent value: {value}")]
    ExpectedId { value: String },

    #[error("Int cannot represent non-integer value: {value}")]
    ExpectedInteger { value: String },

    #[error("Int cannot represent non 32-bit signed integer value: {value}")]
    IntegerOutOfRange { value: String },

    #[error("Float cannot represent non numeric value: {value}")]
    ExpectedFloat { value: String },

    #[error("Boolean cannot represent a non boolean value: {value}")]
    ExpectedBoolean { value: String },

    #[error("Expected value of type \"{type_name}\" to be an object, found: {value}.")]
    ExpectedObject { type_name: String, value: String },

    #[error(
        "Expected value of type \"{type_name}\" to include required field \"{field_name}\", found: {value}."
    )]
    MissingRequiredField {
        type_name: String,
        field_name: String,
        value: String,
    },

    #[error(
        "Within OneOf Input Object type \"{type_name}\", exactly one field must be specified, and the value for that field must be non-null."
    )]
    InvalidOneOf { type_name: String },

    #[error(
        "Expected value of type \"{type_name}\" not to include unknown field \"{field_name}\", found: {value}."
    )]
    UnknownField {
        type_name: String,
        field_name: String,
        value: String,
    },
}

/// A step into a variable's value: a list index or an input object field.
#[derive(Debug, Clone, PartialEq)]
pub enum PathSegment {
    Index(usize),
    Field(String),
}

/// Where the invalid value sits inside a variable's value, from the outside in.
/// Displayed like graphql-js: empty for the variable itself, otherwise e.g. ` at .a[0].b`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ValuePath(Vec<PathSegment>);

impl fmt::Display for ValuePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return Ok(());
        }
        f.write_str(" at ")?;
        for segment in &self.0 {
            match segment {
                PathSegment::Index(index) => write!(f, "[{index}]")?,
                PathSegment::Field(name) => write!(f, ".{name}")?,
            }
        }
        Ok(())
    }
}

/// An invalid value found by `validate_runtime_value`. The path is collected while the error
/// travels up, so it holds the innermost segment first.
#[derive(Debug, PartialEq)]
pub(crate) struct InvalidValue {
    reversed_path: Vec<PathSegment>,
    reason: InvalidValueReason,
}

impl InvalidValue {
    fn new(reason: InvalidValueReason) -> Self {
        InvalidValue {
            reversed_path: Vec::new(),
            reason,
        }
    }

    pub(crate) fn path(mut self) -> (ValuePath, Box<InvalidValueReason>) {
        self.reversed_path.reverse();
        (ValuePath(self.reversed_path), Box::new(self.reason))
    }
}

/// A variable an operation defines, read once from its parse: what coercion checks a request's
/// values against
#[derive(Debug, Clone)]
pub struct VariableDefinition {
    pub name: String,
    pub ty: TypeNode,
    pub(crate) source: ValueSource,
}

/// Where a variable's value comes from. The values the operation itself holds are checked against
/// the type once, when the operation is read. Validation rejects an operation with a bad one, so
/// those only get here when a plugin stands in for validation.
#[derive(Debug, Clone)]
pub(crate) enum ValueSource {
    /// The request. The variable has no value when the request leaves it out.
    Request,
    /// The request, or this default when it leaves the variable out. Already JSON, so a request
    /// doesn't convert it again.
    RequestOr(Value),
    /// A default that doesn't fit the type. It fails only the requests that leave the variable
    /// out, a request that sends a value never looks at the default.
    RequestOrInvalid(Box<VariableCoercionError>),
    /// A hard-coded argument the router turned into a variable. A request can't set it.
    Fixed(Value),
    /// A hard-coded argument that doesn't fit its type: every request fails.
    InvalidFixed(Box<VariableCoercionError>),
}

// thousands of operations are cached, each with its definitions
const _: () = assert!(size_of::<VariableDefinition>() <= 72);

impl VariableDefinition {
    /// The variables of the operation called `operation_name` (the first one, without a name),
    /// with their defaults checked against the schema
    pub fn of_doc(
        doc: &Doc,
        operation_name: Option<&str>,
        schema_metadata: &SchemaMetadata,
        options: ValidationOptions,
    ) -> Vec<VariableDefinition> {
        let Some(op) = doc
            .ops
            .iter()
            .find(|op| operation_name.is_none() || op.name == operation_name)
        else {
            return Vec::new();
        };
        doc.vars(op.vars)
            .iter()
            .map(|v| {
                let ty = type_node(&v.ty);
                let mut definition = VariableDefinition {
                    name: v.name.to_string(),
                    ty,
                    source: ValueSource::Request,
                };
                if let Some(default) = &v.default {
                    let default = json(doc, default);
                    definition.source = match definition.check(&default, schema_metadata, options) {
                        Ok(()) => ValueSource::RequestOr(default),
                        Err((path, reason)) => ValueSource::RequestOrInvalid(Box::new(
                            VariableCoercionError::InvalidDefaultValue {
                                name: v.name.to_string(),
                                path,
                                reason,
                            },
                        )),
                    };
                }
                definition
            })
            .collect()
    }

    /// Makes this the variable of `argument`, hard-coded as `value`: every request gets it. An
    /// error names the argument the client wrote, as the client never saw the variable.
    pub(crate) fn fix(
        &mut self,
        argument: String,
        value: Value,
        schema_metadata: &SchemaMetadata,
        options: ValidationOptions,
    ) {
        self.source = match self.check(&value, schema_metadata, options) {
            Ok(()) => ValueSource::Fixed(value),
            Err((path, reason)) => {
                ValueSource::InvalidFixed(Box::new(VariableCoercionError::InvalidArgumentValue {
                    argument,
                    path,
                    reason,
                }))
            }
        };
    }

    fn check(
        &self,
        value: &Value,
        schema_metadata: &SchemaMetadata,
        options: ValidationOptions,
    ) -> Result<(), (ValuePath, Box<InvalidValueReason>)> {
        validate_runtime_value(value.as_ref(), &self.ty, schema_metadata, options)
            .map_err(InvalidValue::path)
    }
}

fn type_node(ty: &Ty) -> TypeNode {
    match ty {
        Ty::Named(name) => TypeNode::Named(name.to_string()),
        Ty::List(inner) => TypeNode::List(Box::new(type_node(inner))),
        Ty::NonNull(inner) => TypeNode::NonNull(Box::new(type_node(inner))),
    }
}

/// A default value as JSON, once per operation. Object fields sorted by name, the last one wins
/// on repeats.
fn json(doc: &Doc, value: &DocValue) -> Value {
    match value {
        DocValue::Var(_) | DocValue::Null => Value::new_null(),
        DocValue::Int(i) => (*i).into(),
        DocValue::Float(f) => Value::new_f64(*f).unwrap_or_else(Value::new_null),
        DocValue::Str(raw) => doc.string(raw).into(),
        DocValue::Bool(b) => (*b).into(),
        DocValue::Enum(e) => (*e).into(),
        DocValue::List(items) => {
            let mut list = Value::new_array_with(items.len());
            for item in items.iter() {
                list.append_value(json(doc, item));
            }
            list
        }
        // parsed from its text, so the fields stay sorted: an object built with `insert` is a
        // hash map with a random seed
        DocValue::Object(fields) => {
            let fields: std::collections::BTreeMap<&str, Value> =
                fields.iter().map(|(k, v)| (&**k, json(doc, v))).collect();
            // can't fail: this is JSON, and the document's parser allows less nesting than JSON's
            sonic_rs::to_string(&fields)
                .and_then(|text| sonic_rs::from_str(&text))
                .unwrap_or_else(|_| Value::new_null())
        }
    }
}

#[inline]
pub fn collect_variables_with_options(
    variable_definitions: &[VariableDefinition],
    variables_map: &mut HashMap<String, Value>,
    schema_metadata: &SchemaMetadata,
    options: ValidationOptions,
) -> Result<Option<HashMap<String, Value>>, VariableCoercionError> {
    let mut variable_values: HashMap<String, Value> =
        HashMap::with_capacity(variable_definitions.len());

    for variable_definition in variable_definitions {
        let variable_name = variable_definition.name.as_str();
        let variable_type = &variable_definition.ty;

        // the request doesn't set these: a variable it sends under the same name is undeclared
        match &variable_definition.source {
            ValueSource::Fixed(value) => {
                variable_values.insert(variable_name.to_string(), value.clone());
                continue;
            }
            ValueSource::InvalidFixed(err) => return Err((**err).clone()),
            _ => {}
        }

        if let Some(variable_value) = variables_map.remove(variable_name) {
            variable_definition
                .check(&variable_value, schema_metadata, options)
                .map_err(|(path, reason)| VariableCoercionError::InvalidValue {
                    name: variable_name.to_string(),
                    path,
                    reason,
                })?;
            variable_values.insert(variable_name.to_string(), variable_value);
            continue;
        }

        match &variable_definition.source {
            ValueSource::RequestOr(default) => {
                variable_values.insert(variable_name.to_string(), default.clone());
                continue;
            }
            ValueSource::RequestOrInvalid(err) => return Err((**err).clone()),
            _ => {}
        }

        if variable_type.is_non_null() {
            return Err(VariableCoercionError::InvalidValue {
                name: variable_name.to_string(),
                path: ValuePath::default(),
                reason: Box::new(InvalidValueReason::MissingNonNullValue {
                    type_name: variable_type.to_string(),
                }),
            });
        }
    }

    if variable_values.is_empty() {
        Ok(None)
    } else {
        Ok(Some(variable_values))
    }
}

#[inline]
pub(crate) fn validate_runtime_value(
    value: ValueRef,
    type_node: &TypeNode,
    schema_metadata: &SchemaMetadata,
    options: ValidationOptions,
) -> Result<(), InvalidValue> {
    if let ValueRef::Null = value {
        return if type_node.is_non_null() {
            Err(InvalidValue::new(InvalidValueReason::UnexpectedNull {
                type_name: type_node.to_string(),
            }))
        } else {
            Ok(())
        };
    }
    match type_node {
        TypeNode::Named(name) => {
            if let Some(enum_values) = schema_metadata.enum_values.get(name.as_str()) {
                if let ValueRef::String(s) = value {
                    if !enum_values.contains(s) {
                        return Err(InvalidValue::new(InvalidValueReason::InvalidEnumValue {
                            value: s.to_string(),
                            type_name: name.clone(),
                        }));
                    }
                } else {
                    return Err(InvalidValue::new(InvalidValueReason::ExpectedEnumString {
                        type_name: name.clone(),
                        value: inspect(value),
                    }));
                }
            } else if let Some(input_object) = schema_metadata.input_objects.get(name.as_str()) {
                validate_input_object(value, name, input_object, schema_metadata, options)?;
            } else {
                validate_scalar(name, value, options).map_err(InvalidValue::new)?;
            }
        }
        TypeNode::NonNull(inner_type) => {
            // The null check is now handled above, so we can just recurse.
            validate_runtime_value(value, inner_type, schema_metadata, options)?;
        }
        TypeNode::List(inner_type) => {
            if let ValueRef::Array(arr) = value {
                for (index, item) in arr.iter().enumerate() {
                    validate_runtime_value(item.as_ref(), inner_type, schema_metadata, options)
                        .map_err(|mut invalid| {
                            invalid.reversed_path.push(PathSegment::Index(index));
                            invalid
                        })?;
                }
            } else {
                validate_runtime_value(value, inner_type, schema_metadata, options)?;
            }
        }
    }
    Ok(())
}

/// Checks an input object value (spec: "Input Objects", input coercion), in graphql-js's order:
/// the defined fields in schema order, then the keys the type doesn't define. For a OneOf type,
/// the number of keys is checked first, as the spec's "OneOf Input Objects" coercion does.
fn validate_input_object(
    value: ValueRef,
    type_name: &str,
    input_object: &InputObjectInfo,
    schema_metadata: &SchemaMetadata,
    options: ValidationOptions,
) -> Result<(), InvalidValue> {
    let ValueRef::Object(object) = value else {
        return Err(InvalidValue::new(InvalidValueReason::ExpectedObject {
            type_name: type_name.to_string(),
            value: inspect(value),
        }));
    };
    let fields = &input_object.fields;
    let is_known = |key: &str| fields.iter().any(|field| field.name == key);

    if input_object.is_one_of {
        // Unknown fields that are let through don't count, so `{ a: 1, __typename: "X" }` still has
        // exactly one field.
        let mut entries = object
            .iter()
            .filter(|(key, _)| !options.disable_unknown_input_fields_validation || is_known(key));
        let invalid_one_of = || InvalidValueReason::InvalidOneOf {
            type_name: type_name.to_string(),
        };
        match (entries.next(), entries.next()) {
            (Some((key, entry_value)), None) => {
                if matches!(entry_value.as_ref(), ValueRef::Null) {
                    let mut invalid = InvalidValue::new(invalid_one_of());
                    invalid
                        .reversed_path
                        .push(PathSegment::Field(key.to_string()));
                    return Err(invalid);
                }
            }
            _ => return Err(InvalidValue::new(invalid_one_of())),
        }
    }

    for field in fields {
        match object.get(&field.name) {
            Some(field_value) => validate_runtime_value(
                field_value.as_ref(),
                &field.field_type,
                schema_metadata,
                options,
            )
            .map_err(|mut invalid| {
                invalid
                    .reversed_path
                    .push(PathSegment::Field(field.name.to_string()));
                invalid
            })?,
            // A field is required only when it is non-null and has no default.
            None if field.field_type.is_non_null() && !field.has_default => {
                return Err(InvalidValue::new(
                    InvalidValueReason::MissingRequiredField {
                        type_name: type_name.to_string(),
                        field_name: field.name.to_string(),
                        value: inspect(value),
                    },
                ));
            }
            None => {}
        }
    }

    if options.disable_unknown_input_fields_validation {
        return Ok(());
    }

    if let Some((unknown_field, _)) = object.iter().find(|(key, _)| !is_known(key)) {
        return Err(InvalidValue::new(InvalidValueReason::UnknownField {
            type_name: type_name.to_string(),
            field_name: unknown_field.to_string(),
            value: inspect(value),
        }));
    }

    Ok(())
}

/// Checks a value against a built-in scalar. Like Apollo Router, Int and ID only accept JSON
/// numbers written as integers: `1.0` or `1e3` are floats, even with no fractional part.
#[inline]
fn validate_scalar(
    name: &str,
    value: ValueRef,
    options: ValidationOptions,
) -> Result<(), InvalidValueReason> {
    let is_integer = |num: &sonic_rs::Number| num.is_i64() || num.is_u64();
    match (name, &value) {
        ("String", ValueRef::String(_))
        | ("Boolean", ValueRef::Bool(_))
        // The JSON parser only produces finite numbers.
        | ("Float", ValueRef::Number(_)) => Ok(()),
        ("ID", ValueRef::String(_)) => Ok(()),
        ("ID", ValueRef::Number(num)) if is_integer(num) => Ok(()),
        ("Int", ValueRef::Number(num)) if is_integer(num) => {
            if options.disable_int_value_range_validation
                || num.as_i64().is_some_and(|n| i32::try_from(n).is_ok())
            {
                Ok(())
            } else {
                Err(InvalidValueReason::IntegerOutOfRange {
                    value: inspect(value),
                })
            }
        }
        ("String", _) => Err(InvalidValueReason::ExpectedString {
            value: inspect(value),
        }),
        ("ID", _) => Err(InvalidValueReason::ExpectedId {
            value: inspect(value),
        }),
        ("Int", _) => Err(InvalidValueReason::ExpectedInteger {
            value: inspect(value),
        }),
        ("Float", _) => Err(InvalidValueReason::ExpectedFloat {
            value: inspect(value),
        }),
        ("Boolean", _) => Err(InvalidValueReason::ExpectedBoolean {
            value: inspect(value),
        }),
        // Custom scalars and input objects
        _ => Ok(()),
    }
}

/// How graphql-js prints a value in error messages (its `inspect` utility).
fn inspect(value: ValueRef) -> String {
    let mut output = String::new();
    write_inspected(&mut output, value, 0);
    output
}

/// graphql-js prints at most this many list items, and replaces lists and objects nested
/// deeper than `MAX_INSPECT_DEPTH` with `[Array]` / `[Object]`.
const MAX_INSPECT_LIST_ITEMS: usize = 10;
const MAX_INSPECT_DEPTH: usize = 2;

fn write_inspected(output: &mut String, value: ValueRef, depth: usize) {
    match value {
        ValueRef::Null => output.push_str("null"),
        ValueRef::Bool(b) => output.push_str(if b { "true" } else { "false" }),
        ValueRef::Number(num) => match (num.as_i64(), num.as_u64(), num.as_f64()) {
            (Some(n), _, _) => output.push_str(&n.to_string()),
            (_, Some(n), _) => output.push_str(&n.to_string()),
            // Unlike graphql-js, a float with no fractional part keeps its `.0`: Int and ID
            // reject it, and `Int cannot represent non-integer value: 1` would be confusing.
            (_, _, Some(n)) if n.fract() == 0.0 => output.push_str(&format!("{n}.0")),
            (_, _, Some(n)) => output.push_str(&n.to_string()),
            _ => output.push_str(&num.to_string()),
        },
        ValueRef::String(s) => {
            output.push_str(&sonic_rs::to_string(s).unwrap_or_else(|_| format!("{s:?}")))
        }
        ValueRef::Array(arr) => {
            if arr.is_empty() {
                output.push_str("[]");
            } else if depth >= MAX_INSPECT_DEPTH {
                output.push_str("[Array]");
            } else {
                output.push('[');
                for (index, item) in arr.iter().take(MAX_INSPECT_LIST_ITEMS).enumerate() {
                    if index > 0 {
                        output.push_str(", ");
                    }
                    write_inspected(output, item.as_ref(), depth + 1);
                }
                match arr.len().saturating_sub(MAX_INSPECT_LIST_ITEMS) {
                    0 => {}
                    1 => output.push_str(", ... 1 more item"),
                    remaining => output.push_str(&format!(", ... {remaining} more items")),
                }
                output.push(']');
            }
        }
        ValueRef::Object(obj) => {
            if obj.is_empty() {
                output.push_str("{}");
            } else if depth >= MAX_INSPECT_DEPTH {
                output.push_str("[Object]");
            } else {
                output.push_str("{ ");
                for (index, (key, item)) in obj.iter().enumerate() {
                    if index > 0 {
                        output.push_str(", ");
                    }
                    output.push_str(key);
                    output.push_str(": ");
                    write_inspected(output, item.as_ref(), depth + 1);
                }
                output.push_str(" }");
            }
        }
    }
}

#[cfg(test)]
mod tests;
