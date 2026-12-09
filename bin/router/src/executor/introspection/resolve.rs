use std::borrow::Cow;
use std::sync::Arc;

use graphql_tools::parser::query::Value as QueryValue;
use graphql_tools::static_graphql::schema::{
    Definition, Directive, DirectiveDefinition, Document, EnumValue, Field, InputValue, Type,
    TypeDefinition,
};

use crate::query_planner::planner::doc::{
    Dir, Doc, Field as DocField, Op, Range, Sel as DocSel, Value as DocValue,
};
use sonic_rs::JsonValueTrait;

use crate::executor::execution::plan::CoerceVariablesPayload;
use crate::executor::introspection::schema::SchemaMetadata;
use crate::executor::response::value::Value;

pub struct IntrospectionContext {
    pub schema: Arc<Document>,
    pub metadata: Arc<SchemaMetadata>,
    pub variables: Arc<CoerceVariablesPayload>,
}

fn resolve_boolean_variable(
    var_name: &str,
    variables: &Arc<CoerceVariablesPayload>,
) -> Option<bool> {
    variables
        .variables_map
        .as_ref()
        .and_then(|map| map.get(var_name))
        .and_then(|value| value.as_bool())
}

fn resolve_str_variable<'a>(
    var_name: &str,
    variables: &'a Arc<CoerceVariablesPayload>,
) -> Option<&'a str> {
    variables
        .variables_map
        .as_ref()
        .and_then(|map| map.get(var_name))
        .and_then(|value| value.as_str())
}

fn get_deprecation_reason(directives: &[Directive]) -> Option<&str> {
    directives
        .iter()
        .find(|d| d.name == "deprecated")
        .and_then(|d| {
            d.arguments
                .iter()
                .find(|(name, _)| name.as_str() == "reason")
        })
        .and_then(|(_, value)| {
            if let QueryValue::String(s) = value {
                Some(s.as_str())
            } else {
                None
            }
        })
}

fn is_deprecated(directives: &[Directive]) -> bool {
    directives.iter().any(|d| d.name == "deprecated")
}

fn is_deprecated_enum(enum_val: &EnumValue) -> bool {
    is_deprecated(&enum_val.directives)
}

fn get_specified_by_url(directives: &[Directive]) -> Option<&str> {
    directives
        .iter()
        .find(|d| d.name == "specifiedBy")
        .and_then(|d| d.arguments.iter().find(|(name, _)| name.as_str() == "url"))
        .and_then(|(_, value)| {
            if let QueryValue::String(s) = value {
                Some(s.as_str())
            } else {
                None
            }
        })
}

fn is_one_of(directives: &[Directive]) -> bool {
    directives.iter().any(|d| d.name == "oneOf")
}

fn kind_to_str<'exec>(type_def: &'exec TypeDefinition) -> Cow<'exec, str> {
    (match type_def {
        TypeDefinition::Scalar(_) => "SCALAR",
        TypeDefinition::Object(_) => "OBJECT",
        TypeDefinition::Interface(_) => "INTERFACE",
        TypeDefinition::Union(_) => "UNION",
        TypeDefinition::Enum(_) => "ENUM",
        TypeDefinition::InputObject(_) => "INPUT_OBJECT",
    })
    .into()
}

fn resolve_input_value<'exec>(
    iv: &'exec InputValue,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let iv_data = resolve_input_value_selections(iv, selections, ctx);
    Value::Object(iv_data)
}

fn resolve_input_value_selections<'exec>(
    iv: &'exec InputValue,
    selection_items: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Vec<(&'exec str, Value<'exec>)> {
    let mut iv_data: Vec<(&str, Value<'_>)> = Vec::new();
    for field in items(selection_items, ctx) {
        let value = match field.name() {
            "name" => Value::String(iv.name.as_str().into()),
            "description" => iv
                .description
                .as_ref()
                .map_or(Value::Null, |s| Value::String(s.into())),
            "type" => resolve_type(&iv.value_type, field.selections(), ctx),
            "defaultValue" => iv
                .default_value
                .as_ref()
                .map_or_else(|| Value::Null, |ast| Value::String(ast.to_string().into())), // TODO: support default values
            "isDeprecated" => Value::Bool(is_deprecated(&iv.directives)),
            "deprecationReason" => get_deprecation_reason(&iv.directives)
                .map_or(Value::Null, |s| Value::String(s.into())),
            "__typename" => Value::String("__InputValue".into()),
            _ => Value::Null,
        };
        iv_data.push((field.key(), value));
    }
    iv_data
}

fn resolve_field<'exec>(
    f: &'exec Field,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let field_data = resolve_field_selections(f, selections, ctx);
    Value::Object(field_data)
}

fn resolve_field_selections<'exec>(
    f: &'exec Field,
    selection_items: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Vec<(&'exec str, Value<'exec>)> {
    let mut field_data = Vec::new();
    for field in items(selection_items, ctx) {
        let value = match field.name() {
            "name" => Value::String(f.name.as_str().into()),
            "description" => f
                .description
                .as_ref()
                .map_or(Value::Null, |s| Value::String(s.into())),
            "args" => {
                let args: Vec<_> = f
                    .arguments
                    .iter()
                    .map(|arg| resolve_input_value(arg, field.selections(), ctx))
                    .collect();
                Value::Array(args)
            }
            "type" => resolve_type(&f.field_type, field.selections(), ctx),
            "isDeprecated" => Value::Bool(is_deprecated(&f.directives)),
            "deprecationReason" => get_deprecation_reason(&f.directives)
                .map_or(Value::Null, |s| Value::String(s.into())),
            "__typename" => Value::String("__Field".into()),
            _ => Value::Null,
        };
        field_data.push((field.key(), value));
    }
    field_data
}

fn resolve_enum_value<'exec>(
    ev: &'exec EnumValue,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let ev_data = resolve_enum_value_selections(ev, selections, ctx);
    Value::Object(ev_data)
}

fn resolve_enum_value_selections<'exec>(
    ev: &'exec EnumValue,
    selection_items: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Vec<(&'exec str, Value<'exec>)> {
    let mut ev_data = Vec::new();
    for field in items(selection_items, ctx) {
        let value = match field.name() {
            "name" => Value::String(ev.name.as_str().into()),
            "description" => ev
                .description
                .as_ref()
                .map_or(Value::Null, |s| Value::String(s.into())),
            "isDeprecated" => Value::Bool(is_deprecated_enum(ev)),
            "deprecationReason" => get_deprecation_reason(&ev.directives)
                .map_or(Value::Null, |s| Value::String(s.into())),
            "__typename" => Value::String("__EnumValue".into()),
            _ => Value::Null,
        };
        ev_data.push((field.key(), value));
    }
    ev_data
}

fn resolve_type_definition<'exec>(
    type_def: &'exec TypeDefinition,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let type_data = resolve_type_definition_selections(type_def, selections, ctx);
    Value::Object(type_data)
}

fn resolve_type_definition_selections<'exec>(
    type_def: &'exec TypeDefinition,
    selection_items: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Vec<(&'exec str, Value<'exec>)> {
    let mut type_data = Vec::new();

    for field in items(selection_items, ctx) {
        let value = match field.name() {
            "kind" => Value::String(kind_to_str(type_def)),
            "name" => match type_def {
                TypeDefinition::Scalar(s) => Some(&s.name),
                TypeDefinition::Object(o) => Some(&o.name),
                TypeDefinition::Interface(i) => Some(&i.name),
                TypeDefinition::Union(u) => Some(&u.name),
                TypeDefinition::Enum(e) => Some(&e.name),
                TypeDefinition::InputObject(io) => Some(&io.name),
            }
            .map(|s| Value::String(s.into()))
            .unwrap_or(Value::Null),
            "description" => match type_def {
                TypeDefinition::Scalar(s) => s.description.as_ref(),
                TypeDefinition::Object(o) => o.description.as_ref(),
                TypeDefinition::Interface(i) => i.description.as_ref(),
                TypeDefinition::Union(u) => u.description.as_ref(),
                TypeDefinition::Enum(e) => e.description.as_ref(),
                TypeDefinition::InputObject(io) => io.description.as_ref(),
            }
            .map_or(Value::Null, |s| Value::String(s.into())),
            "specifiedByURL" => {
                if let TypeDefinition::Scalar(scalar) = type_def {
                    get_specified_by_url(&scalar.directives)
                        .map_or(Value::Null, |url| Value::String(url.into()))
                } else {
                    Value::Null
                }
            }
            "isOneOf" => {
                if let TypeDefinition::InputObject(type_def) = type_def {
                    Value::Bool(is_one_of(&type_def.directives))
                } else {
                    Value::Null
                }
            }
            "fields" => {
                let fields = match type_def {
                    TypeDefinition::Object(o) => Some(&o.fields),
                    TypeDefinition::Interface(i) => Some(&i.fields),
                    _ => None,
                };
                if let Some(fields) = fields {
                    let include_deprecated =
                        field.bool_arg("includeDeprecated", ctx).unwrap_or(false);

                    let fields_values: Vec<Value<'exec>> = fields
                        .iter()
                        .filter(|f| {
                            !f.name.starts_with("__")
                                && (include_deprecated || !is_deprecated(&f.directives))
                        })
                        .map(|f| resolve_field(f, field.selections(), ctx))
                        .collect();
                    Value::Array(fields_values)
                } else {
                    Value::Null
                }
            }
            "interfaces" => {
                if let TypeDefinition::Object(obj) = type_def {
                    let interface_values: Vec<_> = obj
                        .implements_interfaces
                        .iter()
                        .filter_map(|iface_name| ctx.schema.type_by_name(iface_name))
                        .map(|t| resolve_type_definition(t, field.selections(), ctx))
                        .collect();
                    Value::Array(interface_values)
                } else {
                    Value::Null
                }
            }
            "possibleTypes" => {
                if let TypeDefinition::Interface(_) | TypeDefinition::Union(_) = type_def {
                    let possible_types: Vec<Value<'exec>> = ctx
                        .metadata
                        .possible_types
                        .get_possible_types(type_def.name())
                        .into_iter()
                        .filter(|v| v != type_def.name())
                        .filter_map(|name| ctx.schema.type_by_name(name.as_str()))
                        .map(|t| resolve_type_definition(t, field.selections(), ctx))
                        .collect();
                    Value::Array(possible_types)
                } else {
                    Value::Null
                }
            }
            "enumValues" => {
                if let TypeDefinition::Enum(enum_type) = type_def {
                    let include_deprecated =
                        field.bool_arg("includeDeprecated", ctx).unwrap_or(false);

                    let enum_values: Vec<_> = enum_type
                        .values
                        .iter()
                        .filter(|v| include_deprecated || !is_deprecated_enum(v))
                        .map(|v| resolve_enum_value(v, field.selections(), ctx))
                        .collect();
                    Value::Array(enum_values)
                } else {
                    Value::Null
                }
            }
            "inputFields" => match type_def {
                TypeDefinition::InputObject(io) => {
                    let fields_values: Vec<_> = io
                        .fields
                        .iter()
                        .map(|f| resolve_input_value(f, field.selections(), ctx))
                        .collect();
                    Value::Array(fields_values)
                }
                _ => Value::Null,
            },
            "ofType" => Value::Null,
            "__typename" => Value::String("__Type".into()),
            _ => Value::Null,
        };
        type_data.push((field.key(), value));
    }
    type_data
}
fn resolve_wrapper_type<'exec>(
    kind: &'exec str,
    inner_type: &'exec Type,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let type_data = resolve_wrapper_type_selections(kind, inner_type, selections, ctx);
    Value::Object(type_data)
}

fn resolve_wrapper_type_selections<'exec>(
    kind: &'exec str,
    inner_type: &'exec Type,
    selection_items: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Vec<(&'exec str, Value<'exec>)> {
    let mut type_data = Vec::new();
    for field in items(selection_items, ctx) {
        let value = match field.name() {
            "kind" => Value::String(kind.into()),
            "name" => Value::Null,
            "ofType" => resolve_type(inner_type, field.selections(), ctx),
            "__typename" => Value::String("__Type".into()),
            _ => Value::Null,
        };
        type_data.push((field.key(), value));
    }
    type_data
}

fn resolve_type<'exec>(
    t: &'exec Type,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    match t {
        Type::NamedType(name) => {
            let type_def = ctx.schema.type_by_name(name).unwrap_or_else(|| {
                panic!(
                    "Type '{}' not found in the schema unexpectedly during introspection",
                    name
                );
            });
            resolve_type_definition(type_def, selections, ctx)
        }
        Type::ListType(inner_t) => resolve_wrapper_type("LIST", inner_t, selections, ctx),
        Type::NonNullType(inner_t) => resolve_wrapper_type("NON_NULL", inner_t, selections, ctx),
    }
}

fn resolve_directive<'exec>(
    d: &'exec DirectiveDefinition,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let directive_data = resolve_directive_selections(d, selections, ctx);
    Value::Object(directive_data)
}

fn resolve_directive_selections<'exec>(
    d: &'exec DirectiveDefinition,
    selection_items: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Vec<(&'exec str, Value<'exec>)> {
    let mut directive_data = Vec::new();
    for field in items(selection_items, ctx) {
        let value = match field.name() {
            "name" => Value::String(d.name.as_str().into()),
            "description" => d
                .description
                .as_ref()
                .map_or(Value::Null, |s| Value::String(s.into())),
            "locations" => {
                let locs: Vec<_> = d
                    .locations
                    .iter()
                    .map(|l| Value::String(l.as_str().into()))
                    .collect();
                Value::Array(locs)
            }
            "args" => {
                let args: Vec<_> = d
                    .arguments
                    .iter()
                    .map(|arg| resolve_input_value(arg, field.selections(), ctx))
                    .collect();
                Value::Array(args)
            }
            "isRepeatable" => Value::Bool(d.repeatable),
            "__typename" => Value::String("__Directive".into()),
            _ => Value::Null,
        };
        directive_data.push((field.key(), value));
    }
    directive_data
}

fn resolve_schema_field<'exec>(
    field: Sel<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let schema_data = resolve_schema_selections(field.selections(), ctx);
    Value::Object(schema_data)
}

fn resolve_schema_selections<'exec>(
    set: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Vec<(&'exec str, Value<'exec>)> {
    let mut schema_data = Vec::new();

    for inner_field in items(set, ctx) {
        let value = match inner_field.name() {
            "description" => Value::Null,
            "types" => {
                let types = ctx
                    .schema
                    .type_map()
                    .values()
                    .map(|t| resolve_type_definition(t, inner_field.selections(), ctx))
                    .collect();
                Value::Array(types)
            }
            "queryType" => {
                let query_type = ctx
                    .metadata
                    .query_type_name
                    .as_ref()
                    .and_then(|name| ctx.schema.type_by_name(name))
                    // SAFETY: The query type is guaranteed to exist,
                    // every schema has a query type.
                    .expect("invariant violation: query type is guaranteed to exist because every schema must have a query type");
                resolve_type_definition(query_type, inner_field.selections(), ctx)
            }
            "mutationType" => ctx
                .schema
                .mutation_type_name()
                .and_then(|name| ctx.schema.type_by_name(name))
                .map_or(Value::Null, |t| {
                    resolve_type_definition(t, inner_field.selections(), ctx)
                }),
            "subscriptionType" => ctx
                .schema
                .subscription_type_name()
                .and_then(|name| ctx.schema.type_by_name(name))
                .map_or(Value::Null, |t| {
                    resolve_type_definition(t, inner_field.selections(), ctx)
                }),
            "directives" => {
                let directives = ctx
                    .schema
                    .definitions
                    .iter()
                    .filter_map(|d| match d {
                        Definition::DirectiveDefinition(d) => Some(d),
                        _ => None,
                    })
                    .map(|d| resolve_directive(d, inner_field.selections(), ctx))
                    .collect();
                Value::Array(directives)
            }
            "__typename" => Value::String("__Schema".into()),
            _ => Value::Null,
        };
        schema_data.push((inner_field.key(), value));
    }
    schema_data
}

/// The root fields of an operation the router answers on its own: introspection and the root
/// type's `__typename`, in the client's order, a key the client asks for twice given once
pub fn resolve_introspection<'exec>(
    doc: &'exec Doc<'exec>,
    op: &'exec Op<'exec>,
    root_type_name: &'exec str,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let set = Set { doc, range: op.set };
    let mut data = Value::Object(resolve_root_introspection_selections(
        root_type_name,
        set,
        ctx,
    ));
    dedupe(&mut data);
    data
}

/// The root keys the subgraphs answer: everything but introspection and `__typename`, for
/// putting the subgraphs' values next to `resolve_introspection`'s
pub fn subgraph_root_keys<'exec>(
    doc: &'exec Doc<'exec>,
    op: &'exec Op<'exec>,
    ctx: &IntrospectionContext,
) -> Vec<&'exec str> {
    let set = Set { doc, range: op.set };
    items(set, ctx)
        .into_iter()
        .filter(|field| !matches!(field.name(), "__schema" | "__type" | "__typename"))
        .map(|field| field.key())
        .collect()
}

fn resolve_root_introspection_selections<'exec>(
    root_type_name: &'exec str,
    set: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Vec<(&'exec str, Value<'exec>)> {
    let mut data = Vec::new();
    for field in items(set, ctx) {
        let value = match field.name() {
            "__schema" => resolve_schema_field(field, ctx),
            "__type" => match field.arg("name") {
                Some(DocValue::Str(raw)) => Some(set.doc.string(raw)),
                Some(DocValue::Var(name)) => resolve_str_variable(name, &ctx.variables),
                _ => None,
            }
            .and_then(|name| ctx.schema.type_by_name(name))
            .map_or(Value::Null, |t| {
                resolve_type_definition(t, field.selections(), ctx)
            }),
            "__typename" => Value::String(root_type_name.into()),
            _ => Value::Null,
        };
        data.push((field.key(), value));
    }
    data
}

/// A selection set in the client's parse
#[derive(Clone, Copy)]
struct Set<'e> {
    doc: &'e Doc<'e>,
    range: Range,
}

/// A field in the client's parse
#[derive(Clone, Copy)]
struct Sel<'e> {
    doc: &'e Doc<'e>,
    field: &'e DocField<'e>,
}

impl<'e> Sel<'e> {
    fn name(&self) -> &'e str {
        self.field.name
    }

    fn key(&self) -> &'e str {
        self.field.alias.unwrap_or(self.field.name)
    }

    fn selections(&self) -> Set<'e> {
        Set {
            doc: self.doc,
            range: self.field.set,
        }
    }

    fn arg(&self, name: &str) -> Option<&'e DocValue<'e>> {
        let args = self.doc.args(self.field.args);
        args.iter()
            .find(|arg| arg.name == name)
            .map(|arg| &arg.value)
    }

    fn bool_arg(&self, name: &str, ctx: &IntrospectionContext) -> Option<bool> {
        bool_value(self.arg(name)?, ctx)
    }
}

fn bool_value(value: &DocValue<'_>, ctx: &IntrospectionContext) -> Option<bool> {
    match value {
        DocValue::Bool(value) => Some(*value),
        DocValue::Var(name) => resolve_boolean_variable(name, &ctx.variables),
        _ => None,
    }
}

/// The fields of a set, through its fragments, without the ones `@skip` or `@include` turn off.
/// Introspection types are object types, so every fragment on them applies.
fn items<'e>(set: Set<'e>, ctx: &IntrospectionContext) -> Vec<Sel<'e>> {
    let mut out = Vec::new();
    collect(set, ctx, &mut out, &mut Vec::new());
    out
}

fn collect<'e>(
    set: Set<'e>,
    ctx: &IntrospectionContext,
    out: &mut Vec<Sel<'e>>,
    seen: &mut Vec<&'e str>,
) {
    let doc = set.doc;
    for &sel in doc.set(set.range) {
        if !runs(doc.sel_dirs(sel), doc, ctx) {
            continue;
        }
        let inner = match sel {
            DocSel::Field(i) => {
                out.push(Sel {
                    doc,
                    field: &doc.fields[i as usize],
                });
                continue;
            }
            DocSel::Inline(i) => doc.inlines[i as usize].set,
            DocSel::Spread(i) => {
                let name = doc.spreads[i as usize].name;
                if seen.contains(&name) {
                    continue;
                }
                seen.push(name);
                let Some(fragment) = doc.frags.iter().find(|f| f.name == name) else {
                    continue;
                };
                fragment.set
            }
        };
        collect(Set { doc, range: inner }, ctx, out, seen);
    }
}

fn runs(dirs: &[Dir<'_>], doc: &Doc<'_>, ctx: &IntrospectionContext) -> bool {
    dirs.iter().all(|dir| {
        let condition = || {
            let arg = doc.args(dir.args).iter().find(|arg| arg.name == "if")?;
            bool_value(&arg.value, ctx)
        };
        match dir.name {
            "skip" => condition() != Some(true),
            "include" => condition() != Some(false),
            _ => true,
        }
    })
}

/// One entry per key: a key the client selects twice (in two fragments, say) comes out once,
/// the two selections merged
fn dedupe(value: &mut Value<'_>) {
    match value {
        Value::Object(fields) => {
            let mut merged: Vec<(&str, Value<'_>)> = Vec::with_capacity(fields.len());
            for (key, value) in std::mem::take(fields) {
                match merged.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, existing)) => merge(existing, value),
                    None => merged.push((key, value)),
                }
            }
            merged.iter_mut().for_each(|(_, value)| dedupe(value));
            *fields = merged;
        }
        Value::Array(items) => items.iter_mut().for_each(dedupe),
        _ => {}
    }
}

/// Both sides come from the same schema item, so lists line up
fn merge<'a>(into: &mut Value<'a>, from: Value<'a>) {
    match (into, from) {
        (Value::Object(a), Value::Object(b)) => a.extend(b),
        (Value::Array(a), Value::Array(b)) => {
            a.iter_mut().zip(b).for_each(|(a, b)| merge(a, b));
        }
        _ => {}
    }
}
