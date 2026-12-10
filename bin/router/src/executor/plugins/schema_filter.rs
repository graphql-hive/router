//! A supergraph with parts of it removed, without the plugin touching the AST.
//!
//! A plugin decides, element by element, what stays: [`Supergraph::filter`] calls it with
//! every type, field, argument, input field and enum value, as [`SchemaElement`]s read through
//! the schema view. The router removes what the plugin says no to, then removes what the
//! removals leave dangling, until nothing changes: fields and arguments of a type that's gone,
//! union members and interfaces that are gone, types left with no fields, members or values.
//! The result is built into a new [`Supergraph`] (planner, public schema and all) that a plugin
//! can pick per request with `set_supergraph`.
//!
//! Building a supergraph is as expensive as loading one, so plugins cache the results.
//!
//! [`Supergraph::filter`]: crate::executor::hooks::on_supergraph_load::Supergraph::filter
//! [`Supergraph`]: crate::executor::hooks::on_supergraph_load::Supergraph

use std::collections::HashSet;

use graphql_tools::static_graphql::schema::{
    Definition, Directive, Document, Field, InputValue, Type, TypeDefinition,
};

use crate::executor::schema_view::{
    Directives, EnumValueRef, FieldDefRef, InputValueDefRef, SchemaView, TypeRef,
};
use crate::sdl;

/// An element of the schema a filter decides about
#[derive(Clone, Copy)]
#[non_exhaustive]
pub enum SchemaElement<'a> {
    Type(TypeRef<'a>),
    /// A field of an object or interface
    Field(FieldDefRef<'a>),
    Argument {
        field: FieldDefRef<'a>,
        argument: InputValueDefRef<'a>,
    },
    /// A field of an input object
    InputField {
        input: TypeRef<'a>,
        field: InputValueDefRef<'a>,
    },
    EnumValue {
        enum_type: TypeRef<'a>,
        value: EnumValueRef<'a>,
    },
}

impl<'a> SchemaElement<'a> {
    /// The directives on the element itself, like a `@feature(name: "beta")`
    pub fn directives(&self) -> Directives<'a> {
        match self {
            Self::Type(ty) => ty.directives(),
            Self::Field(field) => field.directives(),
            Self::Argument { argument, .. } => argument.directives(),
            Self::InputField { field, .. } => field.directives(),
            Self::EnumValue { value, .. } => value.directives(),
        }
    }
}

/// What a filter removed, by name
#[derive(Default)]
struct Removed {
    types: HashSet<String>,
    /// `(type, field)`, for object, interface and input object fields
    fields: HashSet<(String, String)>,
    /// `(type, field, argument)`
    arguments: HashSet<(String, String, String)>,
    /// `(enum, value)`
    enum_values: HashSet<(String, String)>,
}

/// `document` without what `keep` says no to, and without what that leaves dangling. The query
/// type stays whatever `keep` says; mutation and subscription types go when nothing is left.
/// `view` is the same schema as our own document, what `keep` reads.
pub(crate) fn filter_document<F>(
    document: &Document,
    view: &sdl::Document<'_>,
    mut keep: F,
) -> Document
where
    F: FnMut(&SchemaElement<'_>) -> bool,
{
    let removed = decide(view, &mut keep);
    let mut document = document.clone();
    apply(&mut document, &removed);
    prune_dangling(&mut document);
    document
}

fn decide<F>(document: &sdl::Document<'_>, keep: &mut F) -> Removed
where
    F: FnMut(&SchemaElement<'_>) -> bool,
{
    let schema = SchemaView::new(document);
    let query = schema.query_type();
    let mut removed = Removed::default();
    for ty in schema.types() {
        if Some(ty.name()) != query && !keep(&SchemaElement::Type(ty)) {
            removed.types.insert(ty.name().to_owned());
            continue;
        }
        for field in ty.fields() {
            if !keep(&SchemaElement::Field(field)) {
                removed
                    .fields
                    .insert((ty.name().to_owned(), field.name().to_owned()));
                continue;
            }
            for argument in field.arguments() {
                if !keep(&SchemaElement::Argument { field, argument }) {
                    removed.arguments.insert((
                        ty.name().to_owned(),
                        field.name().to_owned(),
                        argument.name().to_owned(),
                    ));
                }
            }
        }
        for field in ty.input_fields() {
            if !keep(&SchemaElement::InputField { input: ty, field }) {
                removed
                    .fields
                    .insert((ty.name().to_owned(), field.name().to_owned()));
            }
        }
        for value in ty.enum_values() {
            if !keep(&SchemaElement::EnumValue {
                enum_type: ty,
                value,
            }) {
                removed
                    .enum_values
                    .insert((ty.name().to_owned(), value.name().to_owned()));
            }
        }
    }
    removed
}

fn apply(document: &mut Document, removed: &Removed) {
    document.definitions.retain_mut(|definition| {
        let Definition::TypeDefinition(ty) = definition else {
            return true;
        };
        let name = type_name(ty).to_owned();
        if removed.types.contains(&name) {
            return false;
        }
        let field_removed =
            |field: &str| removed.fields.contains(&(name.clone(), field.to_owned()));
        match ty {
            TypeDefinition::Object(object) => {
                retain_fields(&mut object.fields, &name, removed, field_removed)
            }
            TypeDefinition::Interface(interface) => {
                retain_fields(&mut interface.fields, &name, removed, field_removed)
            }
            TypeDefinition::InputObject(input) => {
                input.fields.retain(|field| !field_removed(&field.name))
            }
            TypeDefinition::Enum(enum_type) => enum_type.values.retain(|value| {
                !removed
                    .enum_values
                    .contains(&(name.clone(), value.name.clone()))
            }),
            TypeDefinition::Scalar(_) | TypeDefinition::Union(_) => {}
        }
        true
    });
}

fn retain_fields(
    fields: &mut Vec<Field>,
    type_name: &str,
    removed: &Removed,
    field_removed: impl Fn(&str) -> bool,
) {
    fields.retain(|field| !field_removed(&field.name));
    for field in fields {
        field.arguments.retain(|argument| {
            !removed.arguments.contains(&(
                type_name.to_owned(),
                field.name.clone(),
                argument.name.clone(),
            ))
        });
    }
}

/// Removes references to types that aren't there, and types that end up empty, until
/// nothing changes
// ponytail: field sets in `@join__field(requires:/provides:)` and `@key` aren't checked; a
// filter that removes a field one of them names makes the supergraph fail to build
fn prune_dangling(document: &mut Document) {
    loop {
        let present = present_types(document);
        let query = document.query_type_name().cloned();
        let mut changed = false;
        document.definitions.retain_mut(|definition| {
            let Definition::TypeDefinition(ty) = definition else {
                return true;
            };
            let keep =
                prune_type(ty, &present, &mut changed) || query.as_deref() == Some(type_name(ty));
            changed |= !keep;
            keep
        });
        if !changed {
            break;
        }
    }
    // a root operation type that's gone goes from the `schema { ... }` block too
    let present = present_types(document);
    for definition in &mut document.definitions {
        if let Definition::SchemaDefinition(schema) = definition {
            for root in [&mut schema.mutation, &mut schema.subscription] {
                if root.as_ref().is_some_and(|name| !present.contains(name)) {
                    *root = None;
                }
            }
        }
    }
}

/// Prunes `ty`'s references; `false` when nothing is left of it
fn prune_type(ty: &mut TypeDefinition, present: &HashSet<String>, changed: &mut bool) -> bool {
    match ty {
        TypeDefinition::Object(object) => {
            prune_fields(&mut object.fields, present, changed);
            retain_present(&mut object.implements_interfaces, present, changed);
            prune_join_directives(&mut object.directives, present, changed);
            !object.fields.is_empty()
        }
        TypeDefinition::Interface(interface) => {
            prune_fields(&mut interface.fields, present, changed);
            retain_present(&mut interface.implements_interfaces, present, changed);
            prune_join_directives(&mut interface.directives, present, changed);
            !interface.fields.is_empty()
        }
        TypeDefinition::Union(union) => {
            retain_present(&mut union.types, present, changed);
            prune_join_directives(&mut union.directives, present, changed);
            !union.types.is_empty()
        }
        TypeDefinition::InputObject(input) => {
            prune_input_values(&mut input.fields, present, changed);
            !input.fields.is_empty()
        }
        TypeDefinition::Enum(enum_type) => !enum_type.values.is_empty(),
        TypeDefinition::Scalar(_) => true,
    }
}

fn prune_fields(fields: &mut Vec<Field>, present: &HashSet<String>, changed: &mut bool) {
    let before = fields.len();
    fields.retain_mut(|field| {
        if !present.contains(named_type(&field.field_type)) {
            return false;
        }
        // a field with a required argument whose type is gone can't be called any more
        let required_gone = field.arguments.iter().any(|argument| {
            matches!(argument.value_type, Type::NonNullType(_))
                && !present.contains(named_type(&argument.value_type))
        });
        if required_gone {
            return false;
        }
        prune_input_values(&mut field.arguments, present, changed);
        true
    });
    *changed |= fields.len() != before;
}

fn prune_input_values(values: &mut Vec<InputValue>, present: &HashSet<String>, changed: &mut bool) {
    let before = values.len();
    values.retain(|value| present.contains(named_type(&value.value_type)));
    *changed |= values.len() != before;
}

fn retain_present(names: &mut Vec<String>, present: &HashSet<String>, changed: &mut bool) {
    let before = names.len();
    names.retain(|name| present.contains(name));
    *changed |= names.len() != before;
}

/// Federation's `@join__implements(interface:)` and `@join__unionMember(member:)` name types
/// too
fn prune_join_directives(
    directives: &mut Vec<Directive>,
    present: &HashSet<String>,
    changed: &mut bool,
) {
    let before = directives.len();
    directives.retain(|directive| {
        let argument = match directive.name.as_str() {
            "join__implements" => "interface",
            "join__unionMember" => "member",
            _ => return true,
        };
        directive
            .arguments
            .iter()
            .find(|(name, _)| name == argument)
            .and_then(|(_, value)| match value {
                graphql_tools::static_graphql::query::Value::String(name) => Some(name),
                _ => None,
            })
            .is_none_or(|name| present.contains(name))
    });
    *changed |= directives.len() != before;
}

fn present_types(document: &Document) -> HashSet<String> {
    let builtins = ["String", "Int", "Float", "Boolean", "ID"];
    document
        .definitions
        .iter()
        .filter_map(|definition| match definition {
            Definition::TypeDefinition(ty) => Some(type_name(ty).to_owned()),
            _ => None,
        })
        .chain(builtins.into_iter().map(str::to_owned))
        .collect()
}

fn named_type(ty: &Type) -> &str {
    match ty {
        Type::NamedType(name) => name,
        Type::ListType(inner) | Type::NonNullType(inner) => named_type(inner),
    }
}

fn type_name(ty: &TypeDefinition) -> &str {
    match ty {
        TypeDefinition::Scalar(ty) => &ty.name,
        TypeDefinition::Object(ty) => &ty.name,
        TypeDefinition::Interface(ty) => &ty.name,
        TypeDefinition::Union(ty) => &ty.name,
        TypeDefinition::Enum(ty) => &ty.name,
        TypeDefinition::InputObject(ty) => &ty.name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::hooks::on_supergraph_load::{Supergraph, SupergraphOptions};
    use crate::query_planner::utils::parsing::parse_schema;

    #[test]
    fn prunes_what_removals_leave_dangling() {
        let document = parse_schema(
            r#"
            type Query { search: [Result] a: A b(by: BFilter!): String c(by: BFilter): String }
            union Result @join__unionMember(graph: X, member: "A") @join__unionMember(graph: X, member: "B") = A | B
            interface Node { id: ID! }
            type A implements Node @join__implements(graph: X, interface: "Node") { id: ID! role: Role }
            type B { id: ID! }
            input BFilter { id: ID }
            enum Role { ADMIN @feature(name: "beta") USER }
            "#,
        );
        let text = document.to_string();
        let view = sdl::parse(&text).unwrap();
        let filtered = filter_document(&document, &view, |element| match element {
            SchemaElement::Type(ty) => !matches!(ty.name(), "B" | "Node" | "BFilter"),
            other => other
                .directives()
                .get("feature")
                .and_then(|feature| feature.argument("name")?.as_str())
                .is_none(),
        });
        let sdl = filtered.to_string();
        // the union keeps A, with its member directive
        assert!(sdl.contains("union Result @join__unionMember(graph: X, member: \"A\") = A"));
        assert!(!sdl.contains("member: \"B\""));
        // A no longer implements the removed interface, directive included
        assert!(sdl.contains("type A {"));
        assert!(!sdl.contains("join__implements"));
        // a required argument of a removed type takes its field along, an optional one goes alone
        assert!(!sdl.contains("b(by"));
        assert!(sdl.contains("c: String"));
        assert!(sdl.contains("enum Role {\n  USER\n}"));
    }

    #[test]
    fn builds_a_working_supergraph_without_the_removed_parts() {
        let sdl = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../e2e/supergraph.graphql"
        ))
        .unwrap();
        let supergraph = Supergraph::from_sdl("test", &sdl, SupergraphOptions::default()).unwrap();
        let filtered = supergraph
            .filter(|element| match element {
                SchemaElement::Type(ty) => !matches!(ty.name(), "Review" | "OneOfTestInput"),
                SchemaElement::Field(field) => !field.is("Product", "internal"),
                SchemaElement::Argument { field, argument } => {
                    !(field.is("Query", "topProducts") && argument.name() == "first")
                }
                _ => true,
            })
            .unwrap();
        let public = &filtered.public_schema.sdl;
        for gone in [
            "type Review",
            "internal",
            "reviews",
            "oneofTest",
            "OneOfTestInput",
            "Subscription",
            "first",
        ] {
            assert!(!public.contains(gone), "{gone} should be gone:\n{public}");
        }
        for kept in [
            "type Product",
            "upload",
            "topProducts: [Product]",
            "type User",
        ] {
            assert!(public.contains(kept), "{kept} should stay:\n{public}");
        }
        assert!(supergraph.public_schema.sdl.contains("type Review"));
    }
}
