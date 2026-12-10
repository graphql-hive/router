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

use crate::executor::schema_view::{
    Directives, EnumValueRef, FieldDefRef, InputValueDefRef, SchemaView, TypeRef,
};
use crate::sdl::{self, Def, Dir, Document, Field, InputValue, Kind, Ty, TypeDef, Value};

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
struct Removed<'a> {
    types: HashSet<&'a str>,
    /// `(type, field)`, for object, interface and input object fields
    fields: HashSet<(&'a str, &'a str)>,
    /// `(type, field, argument)`
    arguments: HashSet<(&'a str, &'a str, &'a str)>,
    /// `(enum, value)`
    enum_values: HashSet<(&'a str, &'a str)>,
}

/// `document` without what `keep` says no to, and without what that leaves dangling. The query
/// type stays whatever `keep` says; mutation and subscription types go when nothing is left.
pub(crate) fn filter_document<'a, F>(document: &Document<'a>, mut keep: F) -> Document<'a>
where
    F: FnMut(&SchemaElement<'_>) -> bool,
{
    let removed = decide(document, &mut keep);
    let mut document = document.clone();
    apply(&mut document, &removed);
    prune_dangling(&mut document);
    document
}

fn decide<'a, F>(document: &'a Document<'_>, keep: &mut F) -> Removed<'a>
where
    F: FnMut(&SchemaElement<'_>) -> bool,
{
    let schema = SchemaView::new(document);
    let query = schema.query_type();
    let mut removed = Removed::default();
    for ty in schema.types() {
        if Some(ty.name()) != query && !keep(&SchemaElement::Type(ty)) {
            removed.types.insert(ty.name());
            continue;
        }
        for field in ty.fields() {
            if !keep(&SchemaElement::Field(field)) {
                removed.fields.insert((ty.name(), field.name()));
                continue;
            }
            for argument in field.arguments() {
                if !keep(&SchemaElement::Argument { field, argument }) {
                    removed
                        .arguments
                        .insert((ty.name(), field.name(), argument.name()));
                }
            }
        }
        for field in ty.input_fields() {
            if !keep(&SchemaElement::InputField { input: ty, field }) {
                removed.fields.insert((ty.name(), field.name()));
            }
        }
        for value in ty.enum_values() {
            if !keep(&SchemaElement::EnumValue {
                enum_type: ty,
                value,
            }) {
                removed.enum_values.insert((ty.name(), value.name()));
            }
        }
    }
    removed
}

fn apply(document: &mut Document<'_>, removed: &Removed<'_>) {
    document.defs.retain_mut(|def| {
        let Def::Type(ty) = def else {
            return true;
        };
        let name = ty.name;
        if removed.types.contains(name) {
            return false;
        }
        ty.fields
            .retain(|field| !removed.fields.contains(&(name, field.name)));
        for field in &mut ty.fields {
            let field_name = field.name;
            field.args.retain(|argument| {
                !removed
                    .arguments
                    .contains(&(name, field_name, argument.name))
            });
        }
        ty.inputs
            .retain(|field| !removed.fields.contains(&(name, field.name)));
        ty.values
            .retain(|value| !removed.enum_values.contains(&(name, value.name)));
        true
    });
}

/// Removes references to types that aren't there, and types that end up empty, until
/// nothing changes
// ponytail: field sets in `@join__field(requires:/provides:)` and `@key` aren't checked; a
// filter that removes a field one of them names makes the supergraph fail to build
fn prune_dangling(document: &mut Document<'_>) {
    let query = document.root_type("query", "Query");
    loop {
        let present = present_types(document);
        let mut changed = false;
        document.defs.retain_mut(|def| {
            let Def::Type(ty) = def else {
                return true;
            };
            // an extension goes with its type, never on its own
            let keep =
                prune_type(ty, &present, &mut changed) || ty.extend || query == Some(ty.name);
            changed |= !keep;
            keep
        });
        if !changed {
            break;
        }
    }
    // a root operation type that's gone goes from the `schema { ... }` block too
    let present = present_types(document);
    for def in &mut document.defs {
        if let Def::Schema(schema) = def {
            schema
                .ops
                .retain(|(op, ty)| *op == "query" || present.contains(ty));
        }
    }
}

/// Prunes `ty`'s references; `false` when nothing is left of it
fn prune_type(ty: &mut TypeDef<'_>, present: &HashSet<&str>, changed: &mut bool) -> bool {
    match ty.kind {
        Kind::Object | Kind::Interface => {
            prune_fields(&mut ty.fields, present, changed);
            retain_present(&mut ty.interfaces, present, changed);
            prune_join_directives(&mut ty.dirs, present, changed);
            !ty.fields.is_empty()
        }
        Kind::Union => {
            retain_present(&mut ty.members, present, changed);
            prune_join_directives(&mut ty.dirs, present, changed);
            !ty.members.is_empty()
        }
        Kind::InputObject => {
            prune_input_values(&mut ty.inputs, present, changed);
            !ty.inputs.is_empty()
        }
        Kind::Enum => !ty.values.is_empty(),
        Kind::Scalar => true,
    }
}

fn prune_fields(fields: &mut Vec<Field<'_>>, present: &HashSet<&str>, changed: &mut bool) {
    let before = fields.len();
    fields.retain_mut(|field| {
        if !present.contains(field.ty.inner()) {
            return false;
        }
        // a field with a required argument whose type is gone can't be called any more
        let required_gone = field.args.iter().any(|argument| {
            matches!(argument.ty, Ty::NonNull(_)) && !present.contains(argument.ty.inner())
        });
        if required_gone {
            return false;
        }
        prune_input_values(&mut field.args, present, changed);
        true
    });
    *changed |= fields.len() != before;
}

fn prune_input_values(
    values: &mut Vec<InputValue<'_>>,
    present: &HashSet<&str>,
    changed: &mut bool,
) {
    let before = values.len();
    values.retain(|value| present.contains(value.ty.inner()));
    *changed |= values.len() != before;
}

fn retain_present(names: &mut Vec<&str>, present: &HashSet<&str>, changed: &mut bool) {
    let before = names.len();
    names.retain(|name| present.contains(name));
    *changed |= names.len() != before;
}

/// Federation's `@join__implements(interface:)` and `@join__unionMember(member:)` name types
/// too
fn prune_join_directives(dirs: &mut Vec<Dir<'_>>, present: &HashSet<&str>, changed: &mut bool) {
    let before = dirs.len();
    dirs.retain(|directive| {
        let argument = match directive.name {
            "join__implements" => "interface",
            "join__unionMember" => "member",
            _ => return true,
        };
        match directive.arg(argument) {
            Some(Value::Str(raw)) => present.contains(&*sdl::unquote(raw)),
            _ => true,
        }
    });
    *changed |= dirs.len() != before;
}

fn present_types<'a>(document: &Document<'a>) -> HashSet<&'a str> {
    let builtins = ["String", "Int", "Float", "Boolean", "ID"];
    document
        .type_defs()
        .map(|ty| ty.name)
        .chain(builtins)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::hooks::on_supergraph_load::{Supergraph, SupergraphOptions};

    #[test]
    fn prunes_what_removals_leave_dangling() {
        let document = sdl::parse(
            r#"
            type Query { search: [Result] a: A b(by: BFilter!): String c(by: BFilter): String }
            union Result @join__unionMember(graph: X, member: "A") @join__unionMember(graph: X, member: "B") = A | B
            interface Node { id: ID! }
            type A implements Node @join__implements(graph: X, interface: "Node") { id: ID! role: Role }
            type B { id: ID! }
            input BFilter { id: ID }
            enum Role { ADMIN @feature(name: "beta") USER }
            "#,
        )
        .unwrap();
        let filtered = filter_document(&document, |element| match element {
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
