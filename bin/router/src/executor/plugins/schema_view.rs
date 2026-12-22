//! The schema a plugin sees, without the router's AST.
//!
//! [`SchemaView`] reads the types of the supergraph, their fields, arguments, input fields and
//! enum values, and the directives on each of them, with their arguments. It's what a plugin
//! needs to collect its own directives once per supergraph load, like `@authorize`, `@hidden`
//! or `@oneOf`.
//!
//! Federation's own types and directives (`join__*`, `link__*`, `@link`) aren't there.
//!
//! None of these types show how the router stores the schema, so that can change without
//! breaking plugins.

use std::fmt;

use std::borrow::Cow;

use crate::query_planner::planner::doc::Ty;
use crate::sdl::{self, Directive, Document, Field, InputValue, Kind, TypeDef};

use crate::executor::operation_view::InputValueRef;

/// What kind of type a type is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TypeKind {
    Scalar,
    Object,
    Interface,
    Union,
    Enum,
    InputObject,
}

/// The schema, see the module docs.
#[derive(Clone, Copy)]
pub struct SchemaView<'a> {
    document: &'a Document<'a>,
}

impl<'a> SchemaView<'a> {
    /// A view of `document`, like one read from a supergraph's SDL with [`crate::sdl::parse`]
    pub fn new(document: &'a Document<'a>) -> Self {
        Self { document }
    }

    pub fn query_type(&self) -> Option<&'a str> {
        self.document.root_type("query", "Query")
    }

    pub fn mutation_type(&self) -> Option<&'a str> {
        self.document.root_type("mutation", "Mutation")
    }

    pub fn subscription_type(&self) -> Option<&'a str> {
        self.document.root_type("subscription", "Subscription")
    }

    /// Every type of the schema, in the order the schema defines them
    pub fn types(&self) -> impl Iterator<Item = TypeRef<'a>> + 'a {
        let document = self.document;
        document
            .type_defs()
            .filter(|ty| !is_federation(ty.name))
            .map(move |definition| TypeRef {
                document,
                definition,
            })
    }

    /// Looks up a type by scanning the schema.
    pub fn get_type(&self, name: &str) -> Option<TypeRef<'a>> {
        self.types().find(|ty| ty.name() == name)
    }
}

/// A description: quotes off, escapes and block indentation worked out
fn description(raw: Option<&str>) -> Option<Cow<'_, str>> {
    raw.map(sdl::unquote)
}

/// A type of the schema
#[derive(Clone, Copy)]
pub struct TypeRef<'a> {
    document: &'a Document<'a>,
    definition: &'a TypeDef<'a>,
}

impl<'a> TypeRef<'a> {
    pub fn name(&self) -> &'a str {
        self.definition.name
    }

    pub fn kind(&self) -> TypeKind {
        match self.definition.kind {
            Kind::Scalar => TypeKind::Scalar,
            Kind::Object => TypeKind::Object,
            Kind::Interface => TypeKind::Interface,
            Kind::Union => TypeKind::Union,
            Kind::Enum => TypeKind::Enum,
            Kind::InputObject => TypeKind::InputObject,
        }
    }

    pub fn description(&self) -> Option<Cow<'a, str>> {
        description(self.definition.description)
    }

    /// The directives on the type
    pub fn directives(&self) -> Directives<'a> {
        Directives::new(self.document, &self.definition.dirs)
    }

    /// The fields, for an object or an interface. Empty for anything else.
    pub fn fields(&self) -> impl Iterator<Item = FieldDefRef<'a>> + 'a {
        let (document, parent_type) = (self.document, self.definition.name);
        self.definition.fields.iter().map(move |field| FieldDefRef {
            document,
            parent_type,
            field,
        })
    }

    pub fn field(&self, name: &str) -> Option<FieldDefRef<'a>> {
        self.fields().find(|field| field.name() == name)
    }

    /// The fields, for an input object. Empty for anything else.
    pub fn input_fields(&self) -> impl Iterator<Item = InputValueDefRef<'a>> + 'a {
        let document = self.document;
        self.definition
            .inputs
            .iter()
            .map(move |value| InputValueDefRef { document, value })
    }

    pub fn input_field(&self, name: &str) -> Option<InputValueDefRef<'a>> {
        self.input_fields().find(|field| field.name() == name)
    }

    /// The interfaces an object or interface implements. Empty for anything else.
    pub fn interfaces(&self) -> impl Iterator<Item = &'a str> + 'a {
        self.definition.interfaces.iter().copied()
    }

    /// The members, for a union. Empty for anything else.
    pub fn union_members(&self) -> impl Iterator<Item = &'a str> + 'a {
        self.definition.members.iter().copied()
    }

    /// The values, for an enum. Empty for anything else.
    pub fn enum_values(&self) -> impl Iterator<Item = EnumValueRef<'a>> + 'a {
        let document = self.document;
        self.definition
            .values
            .iter()
            .map(move |value| EnumValueRef {
                name: value.name,
                directives: Directives::new(document, &value.dirs),
            })
    }
}

/// A field of an object or interface
#[derive(Clone, Copy)]
pub struct FieldDefRef<'a> {
    document: &'a Document<'a>,
    parent_type: &'a str,
    field: &'a Field<'a>,
}

impl<'a> FieldDefRef<'a> {
    pub fn name(&self) -> &'a str {
        self.field.name
    }

    /// The type the field is on
    pub fn parent_type(&self) -> &'a str {
        self.parent_type
    }

    /// Whether this is the field `field_name` of `type_name`
    pub fn is(&self, type_name: &str, field_name: &str) -> bool {
        self.parent_type == type_name && self.field.name == field_name
    }

    pub fn description(&self) -> Option<Cow<'a, str>> {
        description(self.field.description)
    }

    /// The field's type, with its lists and Non-Null
    pub fn field_type(&self) -> WrappedType<'a> {
        WrappedType { ty: &self.field.ty }
    }

    pub fn arguments(&self) -> impl Iterator<Item = InputValueDefRef<'a>> + 'a {
        let document = self.document;
        self.field
            .args
            .iter()
            .map(move |value| InputValueDefRef { document, value })
    }

    pub fn argument(&self, name: &str) -> Option<InputValueDefRef<'a>> {
        self.arguments().find(|argument| argument.name() == name)
    }

    pub fn directives(&self) -> Directives<'a> {
        Directives::new(self.document, &self.field.dirs)
    }
}

/// An argument of a field, or a field of an input object
#[derive(Clone, Copy)]
pub struct InputValueDefRef<'a> {
    document: &'a Document<'a>,
    value: &'a InputValue<'a>,
}

impl<'a> InputValueDefRef<'a> {
    pub fn name(&self) -> &'a str {
        self.value.name
    }

    pub fn description(&self) -> Option<Cow<'a, str>> {
        description(self.value.description)
    }

    pub fn value_type(&self) -> WrappedType<'a> {
        WrappedType { ty: &self.value.ty }
    }

    pub fn default_value(&self) -> Option<InputValueRef<'a>> {
        let document = self.document;
        self.value
            .default
            .as_ref()
            .map(|value| InputValueRef::schema(document, value))
    }

    pub fn directives(&self) -> Directives<'a> {
        Directives::new(self.document, &self.value.dirs)
    }
}

/// A value of an enum
#[derive(Clone, Copy)]
pub struct EnumValueRef<'a> {
    name: &'a str,
    directives: Directives<'a>,
}

impl<'a> EnumValueRef<'a> {
    pub fn name(&self) -> &'a str {
        self.name
    }

    pub fn directives(&self) -> Directives<'a> {
        self.directives
    }
}

/// A type with its lists and Non-Null, like `[ID!]!`. Prints as written in the schema.
#[derive(Clone, Copy)]
pub struct WrappedType<'a> {
    ty: &'a Ty<'a>,
}

impl<'a> WrappedType<'a> {
    /// The named type at the bottom: `ID` for `[ID!]!`
    pub fn name(&self) -> &'a str {
        self.ty.inner()
    }

    pub fn is_non_null(&self) -> bool {
        matches!(self.ty, Ty::NonNull(_))
    }

    /// Whether it's a list, Non-Null or not
    pub fn is_list(&self) -> bool {
        self.list_item().is_some()
    }

    /// The type of the items, for a list: `ID!` for `[ID!]!`
    pub fn list_item(&self) -> Option<WrappedType<'a>> {
        let ty = match self.ty {
            Ty::NonNull(inner) => inner.as_ref(),
            ty => ty,
        };
        match ty {
            Ty::List(item) => Some(WrappedType { ty: item }),
            _ => None,
        }
    }
}

impl fmt::Display for WrappedType<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.ty)
    }
}

/// Directives on a type, field, argument or enum value, in the order they're written
#[derive(Clone, Copy)]
pub struct Directives<'a> {
    document: &'a Document<'a>,
    directives: &'a [Directive<'a>],
}

impl<'a> Directives<'a> {
    fn new(document: &'a Document<'a>, directives: &'a [Directive<'a>]) -> Self {
        Self {
            document,
            directives,
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = DirectiveRef<'a>> + 'a {
        let document = self.document;
        self.directives
            .iter()
            .filter(|directive| !is_federation(directive.name))
            .map(move |directive| DirectiveRef {
                document,
                directive,
            })
    }

    /// The first directive called `name`, without the `@`
    pub fn get(&self, name: &str) -> Option<DirectiveRef<'a>> {
        self.iter().find(|directive| directive.name() == name)
    }

    /// Every directive called `name`, for a repeatable one
    pub fn get_all(&self, name: &'a str) -> impl Iterator<Item = DirectiveRef<'a>> + 'a {
        self.iter()
            .filter(move |directive| directive.name() == name)
    }

    pub fn has(&self, name: &str) -> bool {
        self.get(name).is_some()
    }
}

/// A directive written on the schema, like `@rateLimit(max: 10)`
#[derive(Clone, Copy)]
pub struct DirectiveRef<'a> {
    document: &'a Document<'a>,
    directive: &'a Directive<'a>,
}

impl<'a> DirectiveRef<'a> {
    /// The name, without the `@`
    pub fn name(&self) -> &'a str {
        self.directive.name
    }

    pub fn argument(&self, name: &str) -> Option<InputValueRef<'a>> {
        self.arguments()
            .find(|(argument, _)| *argument == name)
            .map(|(_, value)| value)
    }

    pub fn arguments(&self) -> impl Iterator<Item = (&'a str, InputValueRef<'a>)> + 'a {
        let document = self.document;
        self.directive
            .args
            .iter()
            .map(move |(name, value)| (*name, InputValueRef::schema(document, value)))
    }
}

/// Federation's own types and directives in a supergraph
fn is_federation(name: &str) -> bool {
    name.starts_with("join__") || name.starts_with("link__") || name == "link"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::response_data::DataKind;

    const SCHEMA: &str = r#"
        schema @link(url: "https://specs.apollo.dev/join/v0.3") { query: Query }
        directive @hidden on FIELD_DEFINITION
        directive @rateLimit(max: Int!, window: String = "1m") on FIELD_DEFINITION
        directive @Size(min: Int, max: Int) on ARGUMENT_DEFINITION
        directive @oneOf on INPUT_OBJECT
        enum join__Graph { A @join__graph(name: "a", url: "http://a") }
        type Query @join__type(graph: A) {
            "Searches users"
            users(name: String @Size(min: 2, max: 20), first: Int = 10): [User!]! @rateLimit(max: 5)
            node(by: NodeBy!): Node
        }
        interface Node { id: ID! }
        type User implements Node @join__type(graph: A, key: "id") {
            id: ID!
            notes: String @hidden
            role: Role
        }
        union Search = User
        enum Role { ADMIN @deprecated(reason: "gone") USER }
        input NodeBy @oneOf { id: ID, email: String }
    "#;

    #[test]
    fn reads_types_fields_and_directives_without_federation_internals() {
        let document = sdl::parse(SCHEMA).unwrap();
        let schema = SchemaView::new(&document);
        assert_eq!(schema.query_type(), Some("Query"));
        assert_eq!(schema.mutation_type(), None);

        let names: Vec<_> = schema.types().map(|ty| ty.name()).collect();
        assert_eq!(names, ["Query", "Node", "User", "Search", "Role", "NodeBy"]);

        let query = schema.get_type("Query").unwrap();
        assert_eq!(query.kind(), TypeKind::Object);
        // `@join__type` is federation's, not the schema's
        assert_eq!(query.directives().iter().count(), 0);

        let users = query.field("users").unwrap();
        assert_eq!(users.description().as_deref(), Some("Searches users"));
        assert_eq!(users.field_type().to_string(), "[User!]!");
        assert_eq!(users.field_type().name(), "User");
        assert!(users.field_type().is_list());
        assert!(users.field_type().list_item().unwrap().is_non_null());

        let rate_limit = users.directives().get("rateLimit").unwrap();
        assert_eq!(rate_limit.argument("max").unwrap().as_i64(), Some(5));
        // a default on the directive's definition isn't filled in
        assert!(rate_limit.argument("window").is_none());

        let name = users.argument("name").unwrap();
        let size = name.directives().get("Size").unwrap();
        assert_eq!(size.argument("min").unwrap().as_i64(), Some(2));
        assert_eq!(size.argument("max").unwrap().kind(), DataKind::Number);
        let first = users.argument("first").unwrap();
        assert_eq!(first.default_value().unwrap().as_i64(), Some(10));

        let user = schema.get_type("User").unwrap();
        assert_eq!(user.interfaces().collect::<Vec<_>>(), ["Node"]);
        let hidden: Vec<_> = user
            .fields()
            .filter(|field| field.directives().has("hidden"))
            .map(|field| format!("{}.{}", field.parent_type(), field.name()))
            .collect();
        assert_eq!(hidden, ["User.notes"]);

        let search = schema.get_type("Search").unwrap();
        assert_eq!(search.union_members().collect::<Vec<_>>(), ["User"]);

        let role = schema.get_type("Role").unwrap();
        let admin = role.enum_values().next().unwrap();
        assert_eq!(admin.name(), "ADMIN");
        let reason = admin.directives().get("deprecated").unwrap();
        assert_eq!(reason.argument("reason").unwrap().as_str(), Some("gone"));

        let node_by = schema.get_type("NodeBy").unwrap();
        assert_eq!(node_by.kind(), TypeKind::InputObject);
        assert!(node_by.directives().has("oneOf"));
        let fields: Vec<_> = node_by.input_fields().map(|f| f.name()).collect();
        assert_eq!(fields, ["id", "email"]);
    }
}
