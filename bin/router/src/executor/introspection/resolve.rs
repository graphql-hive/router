use std::borrow::Cow;
use std::sync::Arc;

use crate::query_planner::consumer_schema::ConsumerSchema;
use crate::query_planner::planner::doc::{
    Dir, Doc, Field as DocField, Op, Range, Sel as DocSel, Value as DocValue,
};
use crate::sdl::{self, DirectiveDef, EnumValue, Field, InputValue, Kind, Ty, TypeDef};
use sonic_rs::JsonValueTrait;

use crate::executor::execution::plan::CoerceVariablesPayload;
use crate::executor::introspection::schema::SchemaMetadata;
use crate::executor::response::value::Value;

pub struct IntrospectionContext<'s> {
    pub schema: &'s ConsumerSchema<'s>,
    pub metadata: &'s SchemaMetadata<'s>,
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

/// A string argument of a directive, as text
fn string_arg<'a>(dirs: &'a [sdl::Dir<'a>], dir: &str, arg: &str) -> Option<Cow<'a, str>> {
    let d = dirs.iter().find(|d| d.name == dir)?;
    match d.arg(arg)? {
        sdl::Value::Str(raw) => Some(sdl::unquote(raw)),
        _ => None,
    }
}

fn get_deprecation_reason<'a>(dirs: &'a [sdl::Dir<'a>]) -> Option<Cow<'a, str>> {
    string_arg(dirs, "deprecated", "reason")
}

fn is_deprecated(dirs: &[sdl::Dir<'_>]) -> bool {
    dirs.iter().any(|d| d.name == "deprecated")
}

fn is_one_of(dirs: &[sdl::Dir<'_>]) -> bool {
    dirs.iter().any(|d| d.name == "oneOf")
}

fn description<'a>(desc: Option<&'a str>) -> Value<'a> {
    desc.map_or(Value::Null, |raw| Value::String(sdl::unquote(raw)))
}

fn text_or_null(text: Option<Cow<'_, str>>) -> Value<'_> {
    text.map_or(Value::Null, Value::String)
}

fn kind_to_str(type_def: &TypeDef<'_>) -> &'static str {
    match type_def.kind {
        Kind::Scalar => "SCALAR",
        Kind::Object => "OBJECT",
        Kind::Interface => "INTERFACE",
        Kind::Union => "UNION",
        Kind::Enum => "ENUM",
        Kind::InputObject => "INPUT_OBJECT",
    }
}

fn resolve_input_value<'exec>(
    iv: &'exec InputValue<'exec>,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let mut iv_data: Vec<(&str, Value<'_>)> = Vec::new();
    for field in items(selections, ctx) {
        let value = match field.name() {
            "name" => Value::String(iv.name.into()),
            "description" => description(iv.desc),
            "type" => resolve_type(&iv.ty, field.selections(), ctx),
            "defaultValue" => iv.default.as_ref().map_or(Value::Null, |v| {
                let mut out = String::new();
                default_value(v, &mut out);
                Value::String(out.into())
            }),
            "isDeprecated" => Value::Bool(is_deprecated(&iv.dirs)),
            "deprecationReason" => text_or_null(get_deprecation_reason(&iv.dirs)),
            "__typename" => Value::String("__InputValue".into()),
            _ => Value::Null,
        };
        iv_data.push((field.key(), value));
    }
    Value::Object(iv_data)
}

/// A default value the way it's always been printed: object keys in source order, strings quoted
/// again from their text, floats without a trailing `.0`
fn default_value(v: &sdl::Value<'_>, out: &mut String) {
    use std::fmt::Write;
    match v {
        sdl::Value::Var(n) => {
            out.push('$');
            out.push_str(n);
        }
        sdl::Value::Int(n) => {
            let _ = write!(out, "{n}");
        }
        sdl::Value::Float(n) => {
            let _ = write!(out, "{n}");
        }
        sdl::Value::Str(raw) => quoted(&sdl::unquote(raw), out),
        sdl::Value::Bool(b) => {
            let _ = write!(out, "{b}");
        }
        sdl::Value::Null => out.push_str("null"),
        sdl::Value::Enum(e) => out.push_str(e),
        sdl::Value::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                default_value(item, out);
            }
            out.push(']');
        }
        sdl::Value::Object(fields) => {
            // in the order the schema wrote them
            out.push('{');
            for (i, (k, item)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(k);
                out.push_str(": ");
                default_value(item, out);
            }
            out.push('}');
        }
    }
}

/// A string in quotes, or as a block string when it has line breaks (and nothing that isn't
/// printable)
fn quoted(s: &str, out: &mut String) {
    use std::fmt::Write;
    let has_newline = s.contains('\n');
    let has_nonprintable = s
        .chars()
        .any(|c| !matches!(c, '\n' | '\r' | '\t' | '\u{0020}'..='\u{FFFF}'));
    if !has_newline || has_nonprintable {
        out.push('"');
        for c in s.chars() {
            match c {
                '\r' => out.push_str(r"\r"),
                '\n' => out.push_str(r"\n"),
                '\t' => out.push_str(r"\t"),
                '"' => out.push_str("\\\""),
                '\\' => out.push_str(r"\\"),
                '\u{0020}'..='\u{FFFF}' => out.push(c),
                _ => {
                    let _ = write!(out, "\\u{:04}", c as u32);
                }
            }
        }
        out.push('"');
        return;
    }
    out.push_str("\"\"\"\n");
    for line in s.lines() {
        if !line.trim().is_empty() {
            out.push_str("  ");
            out.push_str(&line.replace("\"\"\"", "\\\"\"\""));
        }
        out.push('\n');
    }
    out.push_str("\"\"\"");
}

fn resolve_field<'exec>(
    f: &'exec Field<'exec>,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let mut field_data = Vec::new();
    for field in items(selections, ctx) {
        let value = match field.name() {
            "name" => Value::String(f.name.into()),
            "description" => description(f.desc),
            "args" => Value::Array(
                f.args
                    .iter()
                    .map(|arg| resolve_input_value(arg, field.selections(), ctx))
                    .collect(),
            ),
            "type" => resolve_type(&f.ty, field.selections(), ctx),
            "isDeprecated" => Value::Bool(is_deprecated(&f.dirs)),
            "deprecationReason" => text_or_null(get_deprecation_reason(&f.dirs)),
            "__typename" => Value::String("__Field".into()),
            _ => Value::Null,
        };
        field_data.push((field.key(), value));
    }
    Value::Object(field_data)
}

fn resolve_enum_value<'exec>(
    ev: &'exec EnumValue<'exec>,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let mut ev_data = Vec::new();
    for field in items(selections, ctx) {
        let value = match field.name() {
            "name" => Value::String(ev.name.into()),
            "description" => description(ev.desc),
            "isDeprecated" => Value::Bool(is_deprecated(&ev.dirs)),
            "deprecationReason" => text_or_null(get_deprecation_reason(&ev.dirs)),
            "__typename" => Value::String("__EnumValue".into()),
            _ => Value::Null,
        };
        ev_data.push((field.key(), value));
    }
    Value::Object(ev_data)
}

fn resolve_type_definition<'exec>(
    type_def: &'exec TypeDef<'exec>,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let mut type_data = Vec::new();
    for field in items(selections, ctx) {
        let value = match field.name() {
            "kind" => Value::String(kind_to_str(type_def).into()),
            "name" => Value::String(type_def.name.into()),
            "description" => description(type_def.desc),
            "specifiedByURL" if type_def.kind == Kind::Scalar => {
                text_or_null(string_arg(&type_def.dirs, "specifiedBy", "url"))
            }
            "isOneOf" if type_def.kind == Kind::InputObject => {
                Value::Bool(is_one_of(&type_def.dirs))
            }
            "fields" if matches!(type_def.kind, Kind::Object | Kind::Interface) => {
                let include_deprecated = field.bool_arg("includeDeprecated", ctx).unwrap_or(false);
                Value::Array(
                    type_def
                        .fields
                        .iter()
                        .filter(|f| {
                            !f.name.starts_with("__")
                                && (include_deprecated || !is_deprecated(&f.dirs))
                        })
                        .map(|f| resolve_field(f, field.selections(), ctx))
                        .collect(),
                )
            }
            "interfaces" if type_def.kind == Kind::Object => Value::Array(
                type_def
                    .interfaces
                    .iter()
                    .filter_map(|name| ctx.schema.type_by_name(name))
                    .map(|t| resolve_type_definition(t, field.selections(), ctx))
                    .collect(),
            ),
            "possibleTypes" if matches!(type_def.kind, Kind::Interface | Kind::Union) => {
                Value::Array(
                    ctx.metadata
                        .possible_types
                        .of(type_def.name)
                        .filter(|&v| v != type_def.name)
                        .filter_map(|name| ctx.schema.type_by_name(name))
                        .map(|t| resolve_type_definition(t, field.selections(), ctx))
                        .collect(),
                )
            }
            "enumValues" if type_def.kind == Kind::Enum => {
                let include_deprecated = field.bool_arg("includeDeprecated", ctx).unwrap_or(false);
                Value::Array(
                    type_def
                        .values
                        .iter()
                        .filter(|v| include_deprecated || !is_deprecated(&v.dirs))
                        .map(|v| resolve_enum_value(v, field.selections(), ctx))
                        .collect(),
                )
            }
            "inputFields" if type_def.kind == Kind::InputObject => Value::Array(
                type_def
                    .inputs
                    .iter()
                    .map(|f| resolve_input_value(f, field.selections(), ctx))
                    .collect(),
            ),
            "__typename" => Value::String("__Type".into()),
            _ => Value::Null,
        };
        type_data.push((field.key(), value));
    }
    Value::Object(type_data)
}

fn resolve_wrapper_type<'exec>(
    kind: &'exec str,
    inner_type: &'exec Ty,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let mut type_data = Vec::new();
    for field in items(selections, ctx) {
        let value = match field.name() {
            "kind" => Value::String(kind.into()),
            "name" => Value::Null,
            "ofType" => resolve_type(inner_type, field.selections(), ctx),
            "__typename" => Value::String("__Type".into()),
            _ => Value::Null,
        };
        type_data.push((field.key(), value));
    }
    Value::Object(type_data)
}

fn resolve_type<'exec>(
    t: &'exec Ty,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    match t {
        Ty::Named(name) => {
            let type_def = ctx.schema.type_by_name(name).unwrap_or_else(|| {
                panic!("Type '{name}' not found in the schema unexpectedly during introspection");
            });
            resolve_type_definition(type_def, selections, ctx)
        }
        Ty::List(inner_t) => resolve_wrapper_type("LIST", inner_t, selections, ctx),
        Ty::NonNull(inner_t) => resolve_wrapper_type("NON_NULL", inner_t, selections, ctx),
    }
}

fn resolve_directive<'exec>(
    d: &'exec DirectiveDef<'exec>,
    selections: Set<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let mut directive_data = Vec::new();
    for field in items(selections, ctx) {
        let value = match field.name() {
            "name" => Value::String(d.name.into()),
            "description" => description(d.desc),
            "locations" => Value::Array(
                d.locations
                    .iter()
                    .map(|&l| Value::String(l.into()))
                    .collect(),
            ),
            "args" => Value::Array(
                d.args
                    .iter()
                    .map(|arg| resolve_input_value(arg, field.selections(), ctx))
                    .collect(),
            ),
            "isRepeatable" => Value::Bool(d.repeatable),
            "__typename" => Value::String("__Directive".into()),
            _ => Value::Null,
        };
        directive_data.push((field.key(), value));
    }
    Value::Object(directive_data)
}

fn resolve_schema_field<'exec>(
    field: Sel<'exec>,
    ctx: &'exec IntrospectionContext,
) -> Value<'exec> {
    let doc = ctx.schema.sdl();
    let root = |op: &str, fallback: &str, field: &Sel<'exec>| {
        doc.root_type(op, fallback)
            .and_then(|name| ctx.schema.type_by_name(name))
            .map_or(Value::Null, |t| {
                resolve_type_definition(t, field.selections(), ctx)
            })
    };
    let mut schema_data = Vec::new();
    for inner_field in items(field.selections(), ctx) {
        let value = match inner_field.name() {
            "description" => Value::Null,
            // every type name once, its first definition
            "types" => Value::Array(
                doc.type_defs()
                    .filter(|t| {
                        ctx.schema
                            .type_by_name(t.name)
                            .is_some_and(|first| std::ptr::eq(first, *t))
                    })
                    .map(|t| resolve_type_definition(t, inner_field.selections(), ctx))
                    .collect(),
            ),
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
            "mutationType" => root("mutation", "Mutation", &inner_field),
            "subscriptionType" => root("subscription", "Subscription", &inner_field),
            "directives" => Value::Array(
                doc.defs
                    .iter()
                    .filter_map(|d| match d {
                        sdl::Def::Directive(d) => Some(d),
                        _ => None,
                    })
                    .map(|d| resolve_directive(d, inner_field.selections(), ctx))
                    .collect(),
            ),
            "__typename" => Value::String("__Schema".into()),
            _ => Value::Null,
        };
        schema_data.push((inner_field.key(), value));
    }
    Value::Object(schema_data)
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

/// The root keys the subgraphs answer: everything but introspection and `__typename`, left
/// out of what the router answers itself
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
                let Some(fragment) = doc.frags.iter().rfind(|f| f.name == name) else {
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
            "include" => condition() == Some(true),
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

#[cfg(test)]
mod tests {
    use crate::sdl::Value;

    #[test]
    fn default_object_keeps_the_schema_order() {
        let mut out = String::new();
        let nested = Value::Object(vec![("y", Value::Null), ("b", Value::Bool(true))]);
        let v = Value::Object(vec![("z", Value::Int(1)), ("a", nested)]);
        super::default_value(&v, &mut out);
        assert_eq!(out, "{z: 1, a: {y: null, b: true}}");
    }
}
