//! An operation as a plugin sees it, without the router's AST.
//!
//! [`OperationView`] reads an operation: its name and type, its variable definitions, and its
//! fields, each with the type it's on, its alias and its arguments. Fragments read as if they
//! were inlined: a field under `... on User` or a `...UserFields` spread reads as a field of
//! `User`. Argument values come with variables filled in.
//!
//! Two hooks give one:
//! - the `on_graphql_validation` start hook: the operation as the client sent it, before
//!   validation. Introspection fields are there. Variables are the raw ones from the request,
//!   and a variable the request doesn't send reads its default.
//! - the `on_execute` start hook: the operation the router is about to run. Variables are
//!   coerced. Introspection fields aren't there (the router answers them on its own), and
//!   neither are fields the router adds for itself.
//!
//! None of these types show how the router stores the operation, so that can change without
//! breaking plugins.

use std::collections::HashMap;

use graphql_tools::static_graphql::query::{
    Definition as ClientDefinition, Directive as ClientDirective, Document as ClientDocument,
    Field as ClientField, OperationDefinition as ClientOperation, Selection as ClientSelection,
    Type as ClientType, Value as GqlValue, VariableDefinition as ClientVariableDefinition,
};
use sonic_rs::{JsonContainerTrait, JsonValueTrait};

use crate::executor::introspection::schema::SchemaMetadata;
use crate::executor::response_data::DataKind;
use crate::executor::utils::consts::TYPENAME_FIELD_NAME;
use crate::query_planner::planner::doc::{
    Dir as DocDir, Doc, Field as DocField, Op as DocOp, OpKind, Range as DocRange, Sel as DocSel,
    Ty as DocTy, Value as DocValue, VarDef as DocVarDef,
};
use crate::query_planner::state::supergraph_state::OperationKind;

type VariablesMap = HashMap<String, sonic_rs::Value>;

/// What kind of operation it is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OperationType {
    Query,
    Mutation,
    Subscription,
}

impl OperationType {
    fn kind(self) -> OperationKind {
        match self {
            Self::Query => OperationKind::Query,
            Self::Mutation => OperationKind::Mutation,
            Self::Subscription => OperationKind::Subscription,
        }
    }
}

/// The operation, see the module docs.
#[derive(Clone, Copy)]
pub struct OperationView<'a> {
    source: Source<'a>,
    ctx: Ctx<'a>,
}

/// Where the operation comes from
#[derive(Clone, Copy)]
enum Source<'a> {
    /// The client's text as the router parsed it (`doc::Doc`)
    Parsed(&'a DocOp<'a>),
    /// As the client sent it
    Client {
        name: Option<&'a str>,
        operation_type: OperationType,
        variables: &'a [ClientVariableDefinition],
        selections: &'a [ClientSelection],
    },
}

impl<'a> OperationView<'a> {
    /// The operation `operation_name` picks in the router's parse of the client's text, like
    /// `from_document` picks it. `without_introspection` leaves out `__schema` and `__type`,
    /// for the operation the router runs.
    pub(crate) fn parsed(
        doc: &'a Doc<'a>,
        operation_name: Option<&str>,
        schema: &'a SchemaMetadata,
        variables: Option<&'a VariablesMap>,
        without_introspection: bool,
    ) -> Option<Self> {
        let mut operations = doc.ops.iter();
        let op = match operation_name {
            Some(wanted) => operations.find(|op| op.name == Some(wanted))?,
            None => {
                let only = operations.next()?;
                if operations.next().is_some() {
                    return None;
                }
                only
            }
        };
        Some(Self {
            source: Source::Parsed(op),
            ctx: Ctx {
                schema,
                variables,
                document: None,
                doc: Some(doc),
                without_introspection,
            },
        })
    }

    /// An operation with nothing in it, for when the client's document doesn't have the one the
    /// router runs (a plugin replaced the document)
    pub(crate) fn empty(schema: &'a SchemaMetadata) -> Self {
        Self {
            source: Source::Client {
                name: None,
                operation_type: OperationType::Query,
                variables: &[],
                selections: &[],
            },
            ctx: Ctx {
                schema,
                variables: None,
                document: None,
                doc: None,
                without_introspection: true,
            },
        }
    }

    /// The operation `operation_name` picks in `document`, like the router picks it: by name,
    /// or the only one without a name. `None` when there's no such operation.
    pub(crate) fn from_document(
        document: &'a ClientDocument,
        operation_name: Option<&str>,
        schema: &'a SchemaMetadata,
        variables: &'a VariablesMap,
    ) -> Option<Self> {
        Self::pick(document, operation_name, schema, Some(variables))
    }

    fn pick(
        document: &'a ClientDocument,
        operation_name: Option<&str>,
        schema: &'a SchemaMetadata,
        variables: Option<&'a VariablesMap>,
    ) -> Option<Self> {
        let mut operations = document.definitions.iter().filter_map(|definition| {
            let ClientDefinition::Operation(operation) = definition else {
                return None;
            };
            Some(match operation {
                ClientOperation::SelectionSet(set) => {
                    (None, OperationType::Query, &[][..], &set.items[..])
                }
                ClientOperation::Query(op) => (
                    op.name.as_deref(),
                    OperationType::Query,
                    &op.variable_definitions[..],
                    &op.selection_set.items[..],
                ),
                ClientOperation::Mutation(op) => (
                    op.name.as_deref(),
                    OperationType::Mutation,
                    &op.variable_definitions[..],
                    &op.selection_set.items[..],
                ),
                ClientOperation::Subscription(op) => (
                    op.name.as_deref(),
                    OperationType::Subscription,
                    &op.variable_definitions[..],
                    &op.selection_set.items[..],
                ),
            })
        });
        let (name, operation_type, variable_definitions, selections) = match operation_name {
            Some(wanted) => operations.find(|(name, ..)| *name == Some(wanted))?,
            None => {
                let only = operations.next()?;
                if operations.next().is_some() {
                    return None;
                }
                only
            }
        };
        Some(Self {
            source: Source::Client {
                name,
                operation_type,
                variables: variable_definitions,
                selections,
            },
            ctx: Ctx {
                schema,
                variables,
                document: Some(document),
                doc: None,
                without_introspection: false,
            },
        })
    }

    /// The operation's name, `None` for an anonymous one
    pub fn name(&self) -> Option<&'a str> {
        match self.source {
            Source::Parsed(op) => op.name,
            Source::Client { name, .. } => name,
        }
    }

    pub fn operation_type(&self) -> OperationType {
        match self.source {
            Source::Parsed(op) => match op.kind {
                OpKind::Shorthand | OpKind::Query => OperationType::Query,
                OpKind::Mutation => OperationType::Mutation,
                OpKind::Subscription => OperationType::Subscription,
            },
            Source::Client { operation_type, .. } => operation_type,
        }
    }

    /// The client's document as text: this operation, the others in the document and its
    /// fragments, printed the same way for the same document
    pub fn print(&self) -> String {
        match (self.ctx.doc, self.ctx.document) {
            (Some(doc), _) => doc.src.to_string(),
            (None, Some(document)) => document.to_string(),
            (None, None) => String::new(),
        }
    }

    /// The schema type the root fields are on, like `Query`
    pub fn root_type(&self) -> &'a str {
        self.ctx
            .schema
            .expect_root_type_name(Some(&self.operation_type().kind()))
    }

    /// The variables the operation declares, in the order it declares them
    pub fn variable_definitions(&self) -> Box<dyn Iterator<Item = VariableDefinitionRef<'a>> + 'a> {
        let ctx = self.ctx;
        match self.source {
            Source::Parsed(op) => {
                Box::new(self.ctx.doc_vars(op.vars).iter().map(move |definition| {
                    VariableDefinitionRef {
                        ctx,
                        definition: VariableSource::Parsed(definition),
                    }
                }))
            }
            Source::Client { variables, .. } => {
                Box::new(
                    variables
                        .iter()
                        .map(move |definition| VariableDefinitionRef {
                            ctx,
                            definition: VariableSource::Client(definition),
                        }),
                )
            }
        }
    }

    /// The value of the variable `name`: coerced in `on_execute`, as sent before that
    pub fn variable(&self, name: &str) -> Option<InputValueRef<'a>> {
        let value = self.ctx.variables?.get(name)?;
        Some(InputValueRef::json(self.ctx.variables, value))
    }

    /// The root fields
    pub fn fields(&self) -> Fields<'a> {
        let items = match self.source {
            Source::Parsed(op) => Items::Parsed(self.ctx.doc_set(op.set).iter()),
            Source::Client { selections, .. } => Items::Client(selections.iter()),
        };
        Fields::new(self.ctx, items, self.root_type(), true)
    }

    /// Calls `visit` with every field of the operation, parents before their children
    ///
    /// ```ignore
    /// let operation = payload.operation();
    /// let mut cost = 0;
    /// operation.walk_fields(|field| {
    ///     if let Some(first) = field.argument("first").and_then(|v| v.as_i64()) {
    ///         cost += first;
    ///     }
    /// });
    /// ```
    pub fn walk_fields<F: FnMut(&FieldRef<'a>)>(&self, mut visit: F) {
        fn walk<'a, F: FnMut(&FieldRef<'a>)>(fields: Fields<'a>, visit: &mut F) {
            for field in fields {
                visit(&field);
                walk(field.fields(), visit);
            }
        }
        walk(self.fields(), &mut visit);
    }
}

/// A variable the operation declares
#[derive(Clone, Copy)]
pub struct VariableDefinitionRef<'a> {
    ctx: Ctx<'a>,
    definition: VariableSource<'a>,
}

#[derive(Clone, Copy)]
enum VariableSource<'a> {
    Parsed(&'a DocVarDef<'a>),
    Client(&'a ClientVariableDefinition),
}

impl<'a> VariableDefinitionRef<'a> {
    /// The name, without the `$`
    pub fn name(&self) -> &'a str {
        match self.definition {
            VariableSource::Parsed(definition) => definition.name,
            VariableSource::Client(definition) => &definition.name,
        }
    }

    /// The named type, without lists and Non-Null: `ID` for `[ID!]!`
    pub fn type_name(&self) -> &'a str {
        match self.definition {
            VariableSource::Parsed(definition) => definition.ty.inner(),
            VariableSource::Client(definition) => {
                let mut ty = &definition.var_type;
                loop {
                    match ty {
                        ClientType::NamedType(name) => return name,
                        ClientType::ListType(inner) | ClientType::NonNullType(inner) => ty = inner,
                    }
                }
            }
        }
    }

    pub fn is_non_null(&self) -> bool {
        match self.definition {
            VariableSource::Parsed(definition) => definition.ty.is_non_null(),
            VariableSource::Client(definition) => {
                matches!(definition.var_type, ClientType::NonNullType(_))
            }
        }
    }

    /// Whether the type is a list, Non-Null or not
    pub fn is_list(&self) -> bool {
        match self.definition {
            VariableSource::Parsed(definition) => match &definition.ty {
                DocTy::NonNull(inner) => matches!(**inner, DocTy::List(_)),
                DocTy::List(_) => true,
                DocTy::Named(_) => false,
            },
            VariableSource::Client(definition) => match &definition.var_type {
                ClientType::NonNullType(inner) => matches!(**inner, ClientType::ListType(_)),
                ClientType::ListType(_) => true,
                ClientType::NamedType(_) => false,
            },
        }
    }

    /// The type as it's written in the operation, like `[ID!]!`
    pub fn type_signature(&self) -> String {
        match self.definition {
            VariableSource::Parsed(definition) => definition.ty.to_string(),
            VariableSource::Client(definition) => definition.var_type.to_string(),
        }
    }

    /// The value the operation runs with: coerced in `on_execute`, before that the one the
    /// request sends, or the default
    pub fn value(&self) -> Option<InputValueRef<'a>> {
        let sent = self
            .ctx
            .variables
            .and_then(|variables| variables.get(self.name()))
            .map(|value| InputValueRef::json(self.ctx.variables, value));
        match self.definition {
            VariableSource::Parsed(definition) => sent.or_else(|| {
                let default = definition.default.as_ref()?;
                Some(InputValueRef::doc(
                    self.ctx.variables,
                    self.ctx.doc?,
                    default,
                ))
            }),
            VariableSource::Client(definition) => sent.or_else(|| {
                let default = definition.default_value.as_ref()?;
                Some(InputValueRef::gql(self.ctx.variables, default))
            }),
        }
    }
}

/// A field of the operation
#[derive(Clone, Copy)]
pub struct FieldRef<'a> {
    ctx: Ctx<'a>,
    field: FieldSource<'a>,
    parent_type: &'a str,
    included: bool,
}

#[derive(Clone, Copy)]
enum FieldSource<'a> {
    Parsed(&'a DocField<'a>),
    Client(&'a ClientField),
}

impl<'a> FieldRef<'a> {
    /// The field's name in the schema
    pub fn name(&self) -> &'a str {
        match self.field {
            FieldSource::Parsed(field) => field.name,
            FieldSource::Client(field) => &field.name,
        }
    }

    pub fn alias(&self) -> Option<&'a str> {
        match self.field {
            FieldSource::Parsed(field) => field.alias,
            FieldSource::Client(field) => field.alias.as_deref(),
        }
    }

    /// The key the field's value has in the response: its alias, or its name
    pub fn response_key(&self) -> &'a str {
        self.alias().unwrap_or(self.name())
    }

    /// The type the field is on. Under `... on User`, that's `User`.
    pub fn parent_type(&self) -> &'a str {
        self.parent_type
    }

    /// Whether this is the field `field_name` of `type_name`
    pub fn is(&self, type_name: &str, field_name: &str) -> bool {
        self.parent_type == type_name && self.name() == field_name
    }

    /// The field's named type in the schema, without lists and Non-Null. `None` when the
    /// schema doesn't know the field.
    pub fn type_name(&self) -> Option<&'a str> {
        match self.name() {
            TYPENAME_FIELD_NAME => return Some("String"),
            "__schema" => return Some("__Schema"),
            "__type" => return Some("__Type"),
            _ => {}
        }
        self.ctx
            .schema
            .get_type_fields(self.parent_type)?
            .get(self.name())
            .map(|field| field.output_type_name.as_str())
    }

    /// Whether the field selects fields under it
    pub fn is_leaf(&self) -> bool {
        match self.field {
            FieldSource::Parsed(field) => field.set.0 == field.set.1,
            FieldSource::Client(field) => field.selection_set.items.is_empty(),
        }
    }

    /// Whether the field runs with these variables: `@skip` and `@include` on it, or on a
    /// fragment around it, can leave it out
    pub fn is_included(&self) -> bool {
        self.included
    }

    pub fn argument(&self, name: &str) -> Option<InputValueRef<'a>> {
        self.arguments()
            .find(|(argument, _)| *argument == name)
            .map(|(_, value)| value)
    }

    /// The arguments the operation passes, with variables filled in
    pub fn arguments(&self) -> Box<dyn Iterator<Item = (&'a str, InputValueRef<'a>)> + 'a> {
        let variables = self.ctx.variables;
        match self.field {
            FieldSource::Parsed(field) => {
                let Some(doc) = self.ctx.doc else {
                    return Box::new(std::iter::empty());
                };
                Box::new(
                    doc.args(field.args)
                        .iter()
                        .map(move |arg| (arg.name, InputValueRef::doc(variables, doc, &arg.value))),
                )
            }
            FieldSource::Client(field) => {
                Box::new(field.arguments.iter().map(move |(name, value)| {
                    (name.as_str(), InputValueRef::gql(variables, value))
                }))
            }
        }
    }

    /// The fields under this one
    pub fn fields(&self) -> Fields<'a> {
        let items = match self.field {
            FieldSource::Parsed(field) => Items::Parsed(self.ctx.doc_set(field.set).iter()),
            FieldSource::Client(field) => Items::Client(field.selection_set.items.iter()),
        };
        Fields::new(
            self.ctx,
            items,
            self.type_name().unwrap_or_default(),
            self.included,
        )
    }
}

/// Fields of a selection, fragments inlined. See [`OperationView::fields`].
pub struct Fields<'a> {
    ctx: Ctx<'a>,
    /// A level per fragment we're in
    // ponytail: one small Vec per iterator, a fixed-size stack if a profile shows it
    stack: Vec<Frame<'a>>,
}

struct Frame<'a> {
    items: Items<'a>,
    /// The type the items are on
    parent_type: &'a str,
    /// Whether the items run
    included: bool,
    /// The named fragment the items are in, to stop on a cycle
    fragment: Option<&'a str>,
}

enum Items<'a> {
    Parsed(std::slice::Iter<'a, DocSel>),
    Client(std::slice::Iter<'a, ClientSelection>),
}

impl<'a> Fields<'a> {
    fn new(ctx: Ctx<'a>, items: Items<'a>, parent_type: &'a str, included: bool) -> Self {
        Self {
            ctx,
            stack: vec![Frame {
                items,
                parent_type,
                included,
                fragment: None,
            }],
        }
    }
}

impl<'a> Iterator for Fields<'a> {
    type Item = FieldRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let ctx = self.ctx;
        loop {
            let frame = self.stack.last_mut()?;
            let (parent_type, included) = (frame.parent_type, frame.included);
            let next = match &mut frame.items {
                Items::Parsed(items) => items.next().copied().map(Selected::Parsed),
                Items::Client(items) => items.next().map(Selected::Client),
            };
            let Some(next) = next else {
                self.stack.pop();
                continue;
            };
            match next {
                Selected::Parsed(sel) => {
                    let Some(doc) = ctx.doc else { continue };
                    let runs = ctx.doc_directives_run(doc.sel_dirs(sel));
                    let (condition, set, fragment) = match sel {
                        DocSel::Field(i) => {
                            let field = &doc.fields[i as usize];
                            let introspection = field.name == "__schema" || field.name == "__type";
                            if ctx.without_introspection && introspection {
                                continue;
                            }
                            return Some(FieldRef {
                                ctx,
                                field: FieldSource::Parsed(field),
                                parent_type,
                                included: included && runs,
                            });
                        }
                        DocSel::Inline(i) => {
                            let inline = &doc.inlines[i as usize];
                            (inline.cond, inline.set, None)
                        }
                        DocSel::Spread(i) => {
                            let name = doc.spreads[i as usize].name;
                            // the operation isn't validated yet, a fragment can spread itself
                            let cycle = self.stack.iter().any(|frame| frame.fragment == Some(name));
                            let Some(fragment) =
                                doc.frags.iter().find(|f| f.name == name).filter(|_| !cycle)
                            else {
                                continue;
                            };
                            (Some(fragment.cond), fragment.set, Some(name))
                        }
                    };
                    self.stack.push(Frame {
                        items: Items::Parsed(doc.set(set).iter()),
                        parent_type: condition.unwrap_or(parent_type),
                        included: included && runs,
                        fragment,
                    });
                }
                // answered by the router on its own
                Selected::Client(ClientSelection::Field(field))
                    if ctx.without_introspection
                        && (field.name == "__schema" || field.name == "__type") => {}
                Selected::Client(ClientSelection::Field(field)) => {
                    return Some(FieldRef {
                        ctx,
                        field: FieldSource::Client(field),
                        parent_type,
                        included: included && ctx.directives_run(&field.directives),
                    });
                }
                Selected::Client(ClientSelection::InlineFragment(fragment)) => {
                    self.stack.push(Frame {
                        items: Items::Client(fragment.selection_set.items.iter()),
                        parent_type: fragment
                            .type_condition
                            .as_ref()
                            .map_or(parent_type, |condition| condition.as_ref()),
                        included: included && ctx.directives_run(&fragment.directives),
                        fragment: None,
                    });
                }
                Selected::Client(ClientSelection::FragmentSpread(spread)) => {
                    let name = spread.fragment_name.as_str();
                    // the operation isn't validated yet, a fragment can spread itself
                    let cycle = self.stack.iter().any(|frame| frame.fragment == Some(name));
                    let Some(fragment) = ctx.fragment(name).filter(|_| !cycle) else {
                        continue;
                    };
                    self.stack.push(Frame {
                        items: Items::Client(fragment.selection_set.items.iter()),
                        parent_type: fragment.type_condition.as_ref(),
                        included: included && ctx.directives_run(&spread.directives),
                        fragment: Some(name),
                    });
                }
            }
        }
    }
}

enum Selected<'a> {
    Parsed(DocSel),
    Client(&'a ClientSelection),
}

/// An input value: an argument, a variable's value, or a value in the schema (a directive's
/// argument, a default). Enum values read as strings.
#[derive(Clone, Copy)]
pub struct InputValueRef<'a> {
    variables: Option<&'a VariablesMap>,
    inner: Inner<'a>,
    /// The variable the operation passed here, when it passed one
    variable: Option<&'a str>,
}

#[derive(Clone, Copy)]
enum Inner<'a> {
    Json(&'a sonic_rs::Value),
    /// A value written in a client's operation or in the schema
    Gql(&'a GqlValue),
    /// A value written in the client's text, as the router parsed it
    Doc(&'a Doc<'a>, &'a DocValue<'a>),
    Null,
}

impl<'a> InputValueRef<'a> {
    fn json(variables: Option<&'a VariablesMap>, value: &'a sonic_rs::Value) -> Self {
        Self {
            variables,
            inner: Inner::Json(value),
            variable: None,
        }
    }

    /// A value written in the schema, no variables in it
    pub(crate) fn schema(value: &'a GqlValue) -> Self {
        Self::gql(None, value)
    }

    /// A value from the client's operation, a variable in it read from `variables`
    fn gql(variables: Option<&'a VariablesMap>, value: &'a GqlValue) -> Self {
        let (inner, variable) = match value {
            GqlValue::Variable(name) => {
                (Self::variable_value(variables, name), Some(name.as_str()))
            }
            value => (Inner::Gql(value), None),
        };
        Self {
            variables,
            inner,
            variable,
        }
    }

    /// A value from the router's parse of the client's text, a variable in it read from
    /// `variables`
    fn doc(variables: Option<&'a VariablesMap>, doc: &'a Doc<'a>, value: &'a DocValue<'a>) -> Self {
        let (inner, variable) = match value {
            DocValue::Var(name) => (Self::variable_value(variables, name), Some(*name)),
            value => (Inner::Doc(doc, value), None),
        };
        Self {
            variables,
            inner,
            variable,
        }
    }

    fn variable_value(variables: Option<&'a VariablesMap>, name: &str) -> Inner<'a> {
        variables
            .and_then(|variables| variables.get(name))
            .map_or(Inner::Null, Inner::Json)
    }

    /// The variable's name when the operation passed `$name` here instead of writing the value
    /// inline. The value itself still reads from the variables.
    pub fn variable_name(&self) -> Option<&'a str> {
        self.variable
    }

    pub fn kind(&self) -> DataKind {
        match self.inner {
            Inner::Null => DataKind::Null,
            Inner::Json(value) if value.is_boolean() => DataKind::Boolean,
            Inner::Json(value) if value.is_number() => DataKind::Number,
            Inner::Json(value) if value.is_str() => DataKind::String,
            Inner::Json(value) if value.is_array() => DataKind::List,
            Inner::Json(value) if value.is_object() => DataKind::Object,
            Inner::Json(_) => DataKind::Null,
            Inner::Gql(GqlValue::Boolean(_)) => DataKind::Boolean,
            Inner::Gql(GqlValue::Int(_) | GqlValue::Float(_)) => DataKind::Number,
            Inner::Gql(GqlValue::String(_) | GqlValue::Enum(_)) => DataKind::String,
            Inner::Gql(GqlValue::List(_)) => DataKind::List,
            Inner::Gql(GqlValue::Object(_)) => DataKind::Object,
            Inner::Gql(GqlValue::Null | GqlValue::Variable(_)) => DataKind::Null,
            Inner::Doc(_, value) => match value {
                DocValue::Bool(_) => DataKind::Boolean,
                DocValue::Int(_) | DocValue::Float(_) => DataKind::Number,
                DocValue::Str(_) | DocValue::Enum(_) => DataKind::String,
                DocValue::List(_) => DataKind::List,
                DocValue::Object(_) => DataKind::Object,
                DocValue::Null | DocValue::Var(_) => DataKind::Null,
            },
        }
    }

    pub fn is_null(&self) -> bool {
        self.kind() == DataKind::Null
    }

    /// The value as a string, for a string or an enum
    pub fn as_str(&self) -> Option<&'a str> {
        match self.inner {
            Inner::Json(value) => value.as_str(),
            Inner::Gql(GqlValue::String(value) | GqlValue::Enum(value)) => Some(value),
            Inner::Doc(doc, DocValue::Str(raw)) => Some(doc.string(raw)),
            Inner::Doc(_, DocValue::Enum(value)) => Some(value),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self.inner {
            Inner::Json(value) => value.as_bool(),
            Inner::Gql(GqlValue::Boolean(value)) => Some(*value),
            Inner::Doc(_, DocValue::Bool(value)) => Some(*value),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self.inner {
            Inner::Json(value) => value.as_i64(),
            Inner::Gql(GqlValue::Int(value)) => value.as_i64(),
            Inner::Doc(_, DocValue::Int(value)) => Some(*value),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self.inner {
            Inner::Json(value) => value.as_f64(),
            Inner::Gql(GqlValue::Float(value)) => Some(*value),
            Inner::Gql(GqlValue::Int(value)) => value.as_i64().map(|value| value as f64),
            Inner::Doc(_, DocValue::Float(value)) => Some(*value),
            Inner::Doc(_, DocValue::Int(value)) => Some(*value as f64),
            _ => None,
        }
    }

    /// The number of items, for a list
    pub fn list_len(&self) -> Option<usize> {
        match self.inner {
            Inner::Json(value) => value.as_array().map(|items| items.len()),
            Inner::Gql(GqlValue::List(items)) => Some(items.len()),
            Inner::Doc(_, DocValue::List(items)) => Some(items.len()),
            _ => None,
        }
    }

    /// The item at `index`, for a list
    pub fn item(&self, index: usize) -> Option<InputValueRef<'a>> {
        let variables = self.variables;
        match self.inner {
            Inner::Json(value) => value
                .as_array()?
                .get(index)
                .map(|item| Self::json(variables, item)),
            Inner::Gql(GqlValue::List(items)) => {
                items.get(index).map(|item| Self::gql(variables, item))
            }
            Inner::Doc(doc, DocValue::List(items)) => {
                items.get(index).map(|item| Self::doc(variables, doc, item))
            }
            _ => None,
        }
    }

    /// The items, for a list. Empty for anything else.
    pub fn items(&self) -> impl Iterator<Item = InputValueRef<'a>> + 'a {
        let value = *self;
        (0..value.list_len().unwrap_or_default()).filter_map(move |index| value.item(index))
    }

    /// The field `key`, for an input object
    pub fn get(&self, key: &str) -> Option<InputValueRef<'a>> {
        let variables = self.variables;
        match self.inner {
            Inner::Json(value) => value
                .as_object()?
                .get(&key)
                .map(|value| Self::json(variables, value)),
            Inner::Gql(GqlValue::Object(fields)) => fields
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| Self::gql(variables, value)),
            Inner::Doc(doc, DocValue::Object(fields)) => fields
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| Self::doc(variables, doc, value)),
            _ => None,
        }
    }

    /// The fields, for an input object. Empty for anything else.
    pub fn entries(&self) -> Box<dyn Iterator<Item = (&'a str, InputValueRef<'a>)> + 'a> {
        let variables = self.variables;
        match self.inner {
            Inner::Json(value) => match value.as_object() {
                Some(fields) => Box::new(
                    fields
                        .iter()
                        .map(move |(key, value)| (key, Self::json(variables, value))),
                ),
                None => Box::new(std::iter::empty()),
            },
            Inner::Gql(GqlValue::Object(fields)) => Box::new(
                fields
                    .iter()
                    .map(move |(key, value)| (key.as_str(), Self::gql(variables, value))),
            ),
            Inner::Doc(doc, DocValue::Object(fields)) => Box::new(
                fields
                    .iter()
                    .map(move |(key, value)| (*key, Self::doc(variables, doc, value))),
            ),
            _ => Box::new(std::iter::empty()),
        }
    }
}

#[derive(Clone, Copy)]
struct Ctx<'a> {
    schema: &'a SchemaMetadata,
    variables: Option<&'a VariablesMap>,
    /// The client's document, for its fragments
    document: Option<&'a ClientDocument>,
    /// The router's parse of the client's text, for `Source::Parsed`
    doc: Option<&'a Doc<'a>>,
    /// Leave out `__schema` and `__type`: the operation the router runs doesn't plan them
    without_introspection: bool,
}

impl<'a> Ctx<'a> {
    fn doc_set(&self, set: DocRange) -> &'a [DocSel] {
        self.doc.map_or(&[], |doc| doc.set(set))
    }

    fn doc_vars(&self, vars: DocRange) -> &'a [DocVarDef<'a>] {
        self.doc.map_or(&[], |doc| doc.vars(vars))
    }

    /// The same as `directives_run`, for directives in the router's parse
    fn doc_directives_run(&self, directives: &[DocDir<'a>]) -> bool {
        let Some(doc) = self.doc else { return true };
        directives.iter().all(|directive| {
            let condition = || {
                let arg = doc.args(directive.args).iter().find(|a| a.name == "if")?;
                InputValueRef::doc(self.variables, doc, &arg.value).as_bool()
            };
            match directive.name {
                "skip" => condition() != Some(true),
                "include" => condition() != Some(false),
                _ => true,
            }
        })
    }

    /// Whether `@skip` and `@include` written in a client's operation let a selection run
    fn directives_run(&self, directives: &[ClientDirective]) -> bool {
        directives.iter().all(|directive| {
            let condition = || {
                let (_, value) = directive.arguments.iter().find(|(name, _)| name == "if")?;
                InputValueRef::gql(self.variables, value).as_bool()
            };
            match directive.name.as_str() {
                "skip" => condition() != Some(true),
                "include" => condition() != Some(false),
                _ => true,
            }
        })
    }

    fn fragment(
        &self,
        name: &str,
    ) -> Option<&'a graphql_tools::static_graphql::query::FragmentDefinition> {
        self.document?
            .definitions
            .iter()
            .find_map(|definition| match definition {
                ClientDefinition::Fragment(fragment) if fragment.name == name => Some(fragment),
                _ => None,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::introspection::schema::SchemaWithMetadata;
    use crate::query_planner::consumer_schema::ConsumerSchema;
    use crate::query_planner::utils::parsing::parse_schema;

    const SCHEMA: &str = r#"
        type Query { node(id: ID!): Node, users(first: Int = 10, filter: Filter): [User] }
        type Mutation { pay(input: PayInput!): Boolean }
        interface Node { id: ID! }
        type User implements Node { id: ID!, name: String, friends(first: Int): [User] }
        input Filter { role: Role, names: [String!] }
        input PayInput { amount: Int!, to: ID! }
        enum Role { ADMIN USER }
    "#;

    fn with_operation(operation: &str, variables: &str, check: impl FnOnce(OperationView<'_>)) {
        let supergraph = parse_schema(SCHEMA);
        let schema = ConsumerSchema::new_from_supergraph(&supergraph, false).schema_metadata();
        let variables: Option<VariablesMap> = Some(sonic_rs::from_str(variables).unwrap());
        let doc = crate::query_planner::planner::doc::parse(operation).unwrap();
        check(OperationView::parsed(&doc, None, &schema, variables.as_ref(), true).unwrap());
    }

    #[test]
    fn reads_fields_through_fragments_with_variables_filled_in() {
        with_operation(
            r#"
            query Q($id: ID!, $role: Role, $withFriends: Boolean!) {
                node(id: $id) { ...U }
                people: users(filter: { role: $role, names: ["a", "b"] }) {
                    name
                    friends(first: 3) @include(if: $withFriends) { id }
                }
            }
            fragment U on User { name }
            "#,
            r#"{"id": "1", "role": "ADMIN", "withFriends": false}"#,
            |operation| {
                assert_eq!(operation.name(), Some("Q"));
                assert_eq!(operation.operation_type(), OperationType::Query);
                assert_eq!(operation.root_type(), "Query");

                let definitions: Vec<_> = operation
                    .variable_definitions()
                    .map(|d| (d.name(), d.type_signature(), d.type_name()))
                    .collect();
                assert_eq!(
                    definitions,
                    [
                        ("id", "ID!".to_string(), "ID"),
                        ("role", "Role".to_string(), "Role"),
                        ("withFriends", "Boolean!".to_string(), "Boolean"),
                    ]
                );
                assert_eq!(operation.variable("id").unwrap().as_str(), Some("1"));

                let mut seen = Vec::new();
                operation.walk_fields(|field| {
                    seen.push((
                        format!("{}.{}", field.parent_type(), field.name()),
                        field.response_key().to_string(),
                        field.is_included(),
                    ));
                });
                assert_eq!(
                    seen,
                    [
                        ("Query.node".into(), "node".into(), true),
                        // the fragment's field reads as a field of `User`
                        ("User.name".into(), "name".into(), true),
                        ("Query.users".into(), "people".into(), true),
                        ("User.name".into(), "name".into(), true),
                        ("User.friends".into(), "friends".into(), false),
                        ("User.id".into(), "id".into(), false),
                    ]
                );

                let people = operation.fields().nth(1).unwrap();
                assert!(people.is("Query", "users"));
                assert_eq!(people.type_name(), Some("User"));
                let filter = people.argument("filter").unwrap();
                assert_eq!(filter.kind(), DataKind::Object);
                // a variable inside an input object, read from the variables
                assert_eq!(filter.get("role").unwrap().as_str(), Some("ADMIN"));
                let names: Vec<_> = filter
                    .get("names")
                    .unwrap()
                    .items()
                    .filter_map(|name| name.as_str())
                    .collect();
                assert_eq!(names, ["a", "b"]);
                let friends = people.fields().nth(1).unwrap();
                assert_eq!(friends.argument("first").unwrap().as_i64(), Some(3));
            },
        );
    }

    #[test]
    fn reads_a_mutation_and_its_input_variable() {
        with_operation(
            r#"mutation Pay($input: PayInput!) { pay(input: $input) }"#,
            r#"{"input": {"amount": 500, "to": "acct_1"}}"#,
            |operation| {
                assert_eq!(operation.operation_type(), OperationType::Mutation);
                let pay = operation.fields().next().unwrap();
                assert!(pay.is_leaf());
                let input = pay.argument("input").unwrap();
                assert_eq!(input.get("amount").unwrap().as_i64(), Some(500));
                let keys: Vec<_> = input.entries().map(|(key, _)| key).collect();
                assert_eq!(keys.len(), 2);
            },
        );
    }

    fn with_client_operation(
        document: &str,
        operation_name: Option<&str>,
        variables: &str,
        check: impl FnOnce(Option<OperationView<'_>>),
    ) {
        let supergraph = parse_schema(SCHEMA);
        let schema = ConsumerSchema::new_from_supergraph(&supergraph, false).schema_metadata();
        let document = graphql_tools::parser::parse_query::<String>(document)
            .unwrap()
            .into_static();
        let variables: VariablesMap = sonic_rs::from_str(variables).unwrap();
        check(OperationView::from_document(
            &document,
            operation_name,
            &schema,
            &variables,
        ));
    }

    #[test]
    fn reads_the_client_document_with_spreads_and_introspection() {
        with_client_operation(
            r#"
            query Other { node(id: "1") { id } }
            query Q($first: Int = 5, $skipName: Boolean!) {
                __schema { queryType { name } }
                users(first: $first) {
                    ...UserFields
                    ... @skip(if: true) { id }
                }
            }
            fragment UserFields on User {
                name @skip(if: $skipName)
                friends(first: 2) { ...Loop }
            }
            fragment Loop on User { id ...Loop }
            "#,
            Some("Q"),
            r#"{"skipName": true}"#,
            |operation| {
                let operation = operation.unwrap();
                assert_eq!(operation.name(), Some("Q"));
                let first = operation.variable_definitions().next().unwrap();
                // not sent, so the default
                assert_eq!(first.value().unwrap().as_i64(), Some(5));

                let mut seen = Vec::new();
                operation.walk_fields(|field| {
                    seen.push((
                        format!("{}.{}", field.parent_type(), field.name()),
                        field.is_included(),
                    ));
                });
                assert_eq!(
                    seen,
                    [
                        ("Query.__schema".to_string(), true),
                        ("__Schema.queryType".to_string(), true),
                        ("__Type.name".to_string(), true),
                        ("Query.users".to_string(), true),
                        ("User.name".to_string(), false),
                        ("User.friends".to_string(), true),
                        // the fragment that spreads itself is read once
                        ("User.id".to_string(), true),
                        ("User.id".to_string(), false),
                    ]
                );
                let users = operation.fields().nth(1).unwrap();
                let first = users.argument("first").unwrap();
                assert_eq!(first.variable_name(), Some("first"));
                // the request didn't send it; the variable's default applies at coercion
                assert!(first.is_null());
            },
        );
    }

    /// Strings read decoded: escapes and block strings, in arguments and in input objects
    #[test]
    fn reads_escaped_and_block_strings() {
        with_operation(
            r#"{ users(filter: { names: ["plain", "a\"b\u0041", """
                 block
                   text
               """] }) { id } }"#,
            "{}",
            |operation| {
                let users = operation.fields().next().unwrap();
                let names: Vec<_> = users
                    .argument("filter")
                    .unwrap()
                    .get("names")
                    .unwrap()
                    .items()
                    .filter_map(|name| name.as_str())
                    .collect();
                assert_eq!(names, ["plain", "a\"bA", "block\n  text"]);
            },
        );
    }

    /// The operation the router runs has no introspection fields
    #[test]
    fn planned_leaves_introspection_out() {
        with_operation(
            "{ __schema { queryType { name } } __type(name: \"User\") { name } users { id } }",
            "{}",
            |operation| {
                let names: Vec<_> = operation.fields().map(|f| f.name()).collect();
                assert_eq!(names, ["users"]);
            },
        );
    }

    #[test]
    fn picks_the_operation_like_the_router() {
        let document = "query A { users { id } } query B { users { name } }";
        with_client_operation(document, None, "{}", |operation| {
            assert!(operation.is_none(), "two operations and no name");
        });
        with_client_operation(document, Some("C"), "{}", |operation| {
            assert!(operation.is_none());
        });
        with_client_operation("{ users { id } }", None, "{}", |operation| {
            let operation = operation.unwrap();
            assert_eq!(operation.operation_type(), OperationType::Query);
            assert_eq!(operation.name(), None);
        });
    }
}
