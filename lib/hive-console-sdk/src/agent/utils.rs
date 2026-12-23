use anyhow::anyhow;
use anyhow::Error;
use moka::sync::Cache;
use sonic_rs::JsonContainerTrait;
use sonic_rs::JsonType;
use sonic_rs::JsonValueTrait;
use sonic_rs::Value as JsonValue;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::collections::HashSet;
use std::hash::Hash;
use std::hash::Hasher;
use std::mem::size_of;
use xxhash_rust::xxh3::Xxh3;

use graphql_tools::doc::{self, Arg, Def, Dir, Doc, OpKind, Sel, Ty, Value};
use graphql_tools::sdl::{Field as FieldDef, Kind, TypeDef};

use crate::schema::Schema;

pub type ReportVariables = HashMap<String, JsonValue>;

enum VariableUsage<'v> {
    /// Every field reachable from the type is reported (`process_variables` off, or no payload).
    Entire,
    /// Only what the payload provides is reported; `None` is an absent variable.
    Provided(Option<&'v JsonValue>),
}

/// The schema coordinates `document` touches: types, fields, arguments, input fields and enum
/// values, plus `Type.field!` / `Type.field.arg!` for the ones given a value.
pub fn collect_schema_coordinates<'a>(
    document: &'a Doc<'a>,
    schema: &'a Schema,
    process_variables_enabled: bool,
    variables: Option<&'a ReportVariables>,
) -> Result<HashSet<String>, Error> {
    let mut collector = Collector {
        doc: document,
        schema,
        coordinates: HashSet::new(),
        used_input_fields: HashSet::new(),
        variables_with_defaults: HashSet::new(),
        variables: variables.filter(|_| process_variables_enabled),
        input_variables: Vec::new(),
        visited_input_object_types: HashSet::new(),
    };

    // definitions in document order: a fragment before the operation doesn't see its defaults
    for def in &document.defs {
        match *def {
            Def::Op(i) => {
                let op = &document.ops[i as usize];
                let root = match op.kind {
                    OpKind::Shorthand | OpKind::Query => schema.root_type("query", "Query"),
                    OpKind::Mutation => schema.root_type("mutation", "Mutation"),
                    OpKind::Subscription => schema.root_type("subscription", "Subscription"),
                };
                // directive arguments aren't coordinates of the operation, so they're skipped
                for var in document.vars(op.vars) {
                    collector.variable_definition(var);
                }
                collector.selection_set(document.set(op.set), root)?;
            }
            Def::Frag(i) => {
                let frag = &document.frags[i as usize];
                let on = schema.type_by_name(frag.cond);
                collector.selection_set(document.set(frag.set), on)?;
            }
        }
    }

    let used_input_fields = std::mem::take(&mut collector.used_input_fields);
    for type_name in used_input_fields {
        collector.input_type(type_name, VariableUsage::Entire);
    }
    if let Some(variables) = collector.variables {
        for (variable_name, type_name) in std::mem::take(&mut collector.input_variables) {
            collector.input_type(
                type_name,
                VariableUsage::Provided(variables.get(variable_name)),
            );
        }
    }
    Ok(collector.coordinates)
}

fn is_builtin_scalar(type_name: &str) -> bool {
    matches!(type_name, "String" | "Int" | "Float" | "Boolean" | "ID")
}

fn field_by_name<'t>(parent: &'t TypeDef<'t>, name: &str) -> Option<&'t FieldDef<'t>> {
    match parent.kind {
        Kind::Object | Kind::Interface => parent.fields.iter().find(|f| f.name == name),
        _ => None,
    }
}

struct Collector<'a> {
    doc: &'a Doc<'a>,
    schema: &'a Schema,
    coordinates: HashSet<String>,
    used_input_fields: HashSet<&'a str>,
    variables_with_defaults: HashSet<&'a str>,
    /// The variables payload, when `process_variables` is enabled and one is available.
    variables: Option<&'a ReportVariables>,
    /// `(variable name, named type)` of every variable definition, expanded against the payload
    /// when `variables` is set.
    input_variables: Vec<(&'a str, &'a str)>,
    visited_input_object_types: HashSet<&'a str>,
}

impl<'a> Collector<'a> {
    fn type_by_name(&self, name: &str) -> Option<&'a TypeDef<'a>> {
        self.schema.type_by_name(name)
    }

    /// a builtin scalar, or a scalar the schema defines
    fn is_scalar(&self, type_name: &str) -> bool {
        is_builtin_scalar(type_name)
            || self
                .type_by_name(type_name)
                .is_some_and(|t| t.kind == Kind::Scalar)
    }

    fn insert_scalar(&mut self, type_name: &str) {
        if self.is_scalar(type_name) {
            self.coordinates.insert(type_name.to_string());
        }
    }

    fn variable_has_value(&self, variable_name: &str) -> bool {
        match self.variables {
            Some(variables) => variables
                .get(variable_name)
                .is_some_and(|value| !value.is_null()),
            None => self.variables_with_defaults.contains(variable_name),
        }
    }

    fn selection_set(
        &mut self,
        set: &'a [Sel],
        parent: Option<&'a TypeDef<'a>>,
    ) -> Result<(), Error> {
        for sel in set {
            match *sel {
                Sel::Field(i) => self.field(&self.doc.fields[i as usize], parent)?,
                Sel::Inline(i) => {
                    let inline = &self.doc.inlines[i as usize];
                    let on = match inline.cond {
                        Some(cond) => self.type_by_name(cond),
                        None => parent,
                    };
                    self.selection_set(self.doc.set(inline.set), on)?;
                }
                // fragment definitions are walked on their own
                Sel::Spread(_) => {}
            }
        }
        Ok(())
    }

    fn field(
        &mut self,
        field: &'a doc::Field<'a>,
        parent: Option<&'a TypeDef<'a>>,
    ) -> Result<(), Error> {
        let Some(parent) = parent else {
            return Err(anyhow!(
                "Unable to find parent type of '{}' field",
                field.name
            ));
        };
        self.coordinates
            .insert(format!("{}.{}", parent.name, field.name));

        let definition = field_by_name(parent, field.name);
        let output = definition.and_then(|d| self.type_by_name(d.ty.inner()));
        // an enum field can return any of its values
        if let Some(output) = output.filter(|t| t.kind == Kind::Enum) {
            for value in &output.values {
                self.coordinates
                    .insert(format!("{}.{}", output.name, value.name));
            }
        }
        // arguments of a field the schema doesn't have aren't reported
        if let Some(definition) = definition {
            for arg in self.doc.args(field.args) {
                self.argument(parent, definition, arg);
            }
        }
        if !field.set.is_empty() {
            self.selection_set(self.doc.set(field.set), output)?;
        }
        Ok(())
    }

    fn argument(&mut self, parent: &TypeDef<'a>, field: &'a FieldDef<'a>, arg: &'a Arg<'a>) {
        let coordinate = format!("{}.{}.{}", parent.name, field.name, arg.name);
        let has_value = match &arg.value {
            Value::Null => false,
            Value::Var(name) => self.variable_has_value(name),
            _ => true,
        };
        if has_value {
            self.coordinates.insert(format!("{coordinate}!"));
        }
        self.coordinates.insert(coordinate);

        let definition = field.args.iter().find(|a| a.name == arg.name);
        if let Some(definition) = definition {
            let type_name = definition.ty.inner();
            match &arg.value {
                Value::Enum(value) => {
                    self.coordinates.insert(format!("{type_name}.{value}"));
                }
                // lists and objects get their own pass in `value`, variables in their definition
                Value::List(_) | Value::Var(_) => {}
                // a custom scalar can take an object
                Value::Object(_) => {
                    if self
                        .type_by_name(type_name)
                        .is_some_and(|t| t.kind == Kind::Scalar)
                    {
                        self.coordinates.insert(type_name.to_string());
                    }
                }
                _ => self.insert_scalar(type_name),
            }
        }
        self.value(&arg.value, definition.map(|d| &d.ty));
    }

    /// Lists and input objects in an argument or a default value, `ty` being the type expected
    /// there, when the schema knows it.
    fn value(&mut self, value: &'a Value<'a>, ty: Option<&'a Ty<'a>>) {
        match value {
            Value::List(items) => {
                if let Some(input_type) = ty.and_then(|t| self.type_by_name(t.inner())) {
                    for item in items {
                        match item {
                            Value::Enum(value) => {
                                self.coordinates
                                    .insert(format!("{}.{}", input_type.name, value));
                            }
                            Value::Object(_) | Value::List(_) | Value::Var(_) => {}
                            _ => {
                                if is_builtin_scalar(input_type.name)
                                    || input_type.kind == Kind::Scalar
                                {
                                    self.coordinates.insert(input_type.name.to_string());
                                }
                            }
                        }
                    }
                }
                // the items are of the list's type, `[A!]!` -> `A!`
                let item_ty = ty.map(|t| match t {
                    Ty::NonNull(inner) => inner.as_ref(),
                    t => t,
                });
                let item_ty = item_ty.and_then(|t| match t {
                    Ty::List(inner) => Some(inner.as_ref()),
                    _ => None,
                });
                for item in items {
                    self.value(item, item_ty);
                }
            }
            Value::Object(fields) => {
                let input_type = ty
                    .and_then(|t| self.type_by_name(t.inner()))
                    .filter(|t| t.kind == Kind::InputObject);
                if let Some(input_type) = input_type {
                    self.object_fields(input_type, fields);
                }
                for (name, field_value) in fields {
                    let field_ty = input_type
                        .and_then(|t| t.inputs.iter().find(|f| f.name == *name))
                        .map(|f| &f.ty);
                    self.value(field_value, field_ty);
                }
            }
            _ => {}
        }
    }

    fn object_fields(&mut self, input_type: &'a TypeDef<'a>, fields: &'a [(&'a str, Value<'a>)]) {
        if fields.is_empty() {
            self.coordinates.insert(input_type.name.to_string());
        }
        for (name, value) in fields {
            let Some(field) = input_type.inputs.iter().find(|f| f.name == *name) else {
                continue;
            };
            let coordinate = format!("{}.{}", input_type.name, field.name);
            let has_value = match value {
                Value::Var(name) => self.variable_has_value(name),
                _ => !matches!(value, Value::Null),
            };
            if has_value {
                self.coordinates.insert(format!("{coordinate}!"));
            }
            self.coordinates.insert(coordinate);

            let type_name = field.ty.inner();
            match value {
                Value::Enum(value) => {
                    self.coordinates.insert(format!("{type_name}.{value}"));
                }
                Value::List(_) => {}
                // a custom scalar can take an object, input objects get their own pass
                Value::Object(_) => {
                    if self
                        .type_by_name(type_name)
                        .is_some_and(|t| t.kind == Kind::Scalar)
                    {
                        self.coordinates.insert(type_name.to_string());
                    }
                }
                // a null input object still counts as the whole thing
                Value::Null => {
                    if let Some(nested) = self
                        .type_by_name(type_name)
                        .filter(|t| t.kind == Kind::InputObject)
                    {
                        self.input_object_fields(nested);
                    }
                }
                _ => self.insert_scalar(type_name),
            }
        }
    }

    fn variable_definition(&mut self, var: &'a doc::VarDef<'a>) {
        if var.default.is_some() {
            self.variables_with_defaults.insert(var.name);
        }
        let type_name = var.ty.inner();
        if self.variables.is_some() {
            self.input_variables.push((var.name, type_name));
        } else {
            let mut reachable = Vec::new();
            self.reachable_types(type_name, &mut reachable);
            self.used_input_fields.extend(reachable);
        }
        if let Some(default) = &var.default {
            self.default_value(type_name, default);
            self.value(default, Some(&var.ty));
        }
    }

    /// `type_name` and every type its input fields reach
    fn reachable_types(&self, type_name: &'a str, visited: &mut Vec<&'a str>) {
        if visited.contains(&type_name) {
            return;
        }
        visited.push(type_name);
        if let Some(input) = self
            .type_by_name(type_name)
            .filter(|t| t.kind == Kind::InputObject)
        {
            for field in &input.inputs {
                self.reachable_types(field.ty.inner(), visited);
            }
        }
    }

    fn default_value(&mut self, type_name: &str, value: &Value<'a>) {
        match value {
            Value::Object(fields) => {
                let Some(input) = self
                    .type_by_name(type_name)
                    .filter(|t| t.kind == Kind::InputObject)
                else {
                    return;
                };
                for (name, field_value) in fields {
                    let Some(field) = input.inputs.iter().find(|f| f.name == *name) else {
                        continue;
                    };
                    // a default gives the field a value
                    let coordinate = format!("{}.{}", type_name, name);
                    self.coordinates.insert(format!("{coordinate}!"));
                    self.coordinates.insert(coordinate);
                    self.default_value(field.ty.inner(), field_value);
                }
            }
            Value::List(items) => {
                for item in items {
                    self.default_value(type_name, item);
                }
            }
            Value::Enum(value) => {
                self.coordinates.insert(format!("{type_name}.{value}"));
            }
            // the scalar type comes with the variable definition
            _ => {}
        }
    }

    /// Expands an input type reached through a variable. Leaf types (scalars and enums) are
    /// always reported whole; input objects are either expanded entirely
    /// ([`VariableUsage::Entire`]) or walked along the payload ([`VariableUsage::Provided`]).
    fn input_type(&mut self, type_name: &str, usage: VariableUsage<'_>) {
        let Some(input) = self.type_by_name(type_name) else {
            if is_builtin_scalar(type_name) {
                self.coordinates.insert(type_name.to_string());
            }
            return;
        };
        match input.kind {
            Kind::Scalar => {
                self.coordinates.insert(input.name.to_string());
            }
            Kind::InputObject => match usage {
                VariableUsage::Entire => self.input_object_fields(input),
                VariableUsage::Provided(value) => self.provided_input_fields(input, value),
            },
            Kind::Enum => {
                for value in &input.values {
                    self.coordinates
                        .insert(format!("{}.{}", input.name, value.name));
                }
            }
            _ => {}
        }
    }

    fn provided_input_fields(&mut self, input: &'a TypeDef<'a>, value: Option<&JsonValue>) {
        let Some(value) = value.filter(|value| !value.is_null()) else {
            self.coordinates.insert(input.name.to_string());
            return;
        };
        if let Some(items) = value.as_array() {
            for item in items.iter() {
                self.provided_input_fields(input, Some(item));
            }
            return;
        }
        let Some(entries) = value.as_object() else {
            return;
        };
        if entries.is_empty() {
            self.coordinates.insert(input.name.to_string());
        }
        for (key, field_value) in entries.iter() {
            let Some(field) = input.inputs.iter().find(|field| field.name == key) else {
                continue;
            };
            let coordinate = format!("{}.{}", input.name, field.name);
            if !field_value.is_null() {
                self.coordinates.insert(format!("{coordinate}!"));
            }
            self.coordinates.insert(coordinate);
            self.input_type(field.ty.inner(), VariableUsage::Provided(Some(field_value)));
        }
    }

    fn input_object_fields(&mut self, input: &'a TypeDef<'a>) {
        if !self.visited_input_object_types.insert(input.name) {
            return;
        }
        for field in &input.inputs {
            self.coordinates
                .insert(format!("{}.{}", input.name, field.name));
            self.input_type(field.ty.inner(), VariableUsage::Entire);
        }
    }
}

/// The operation as usage reports carry it: literals blanked (numbers `0`, strings `""`),
/// aliases dropped, selections, arguments, directives and variables sorted, fragments after the
/// operations and sorted by name, printed without ignored characters.
pub fn normalize_operation(document: &Doc<'_>) -> String {
    let mut out = Minified {
        doc: document,
        buf: String::with_capacity(1024),
        word: false,
    };
    let mut defs: Vec<Slot<Def, DEF_PAD>> =
        document.defs.iter().map(|&def| Slot::new(def)).collect();
    defs.sort_unstable_by(|a, b| match (&a.item, &b.item) {
        // operations keep their order, fragments go after them by name
        (Def::Op(_), Def::Op(_)) => Ordering::Equal,
        (Def::Frag(a), Def::Frag(b)) => document.frags[*a as usize]
            .name
            .cmp(document.frags[*b as usize].name),
        (Def::Op(_), Def::Frag(_)) => Ordering::Less,
        (Def::Frag(_), Def::Op(_)) => Ordering::Greater,
    });
    for def in defs {
        match def.item {
            Def::Op(i) => out.operation(&document.ops[i as usize]),
            Def::Frag(i) => out.fragment(&document.frags[i as usize]),
        }
    }
    out.buf
}

// Ignored characters left out: a space only between two words (names, keywords, literals)
struct Minified<'d, 'a> {
    doc: &'d Doc<'a>,
    buf: String,
    word: bool,
}

impl<'d, 'a> Minified<'d, 'a> {
    fn word(&mut self, s: &str) {
        if self.word {
            self.buf.push(' ');
        }
        self.buf.push_str(s);
        self.word = true;
    }

    fn punct(&mut self, s: &str) {
        self.buf.push_str(s);
        self.word = false;
    }

    fn operation(&mut self, op: &doc::Op<'a>) {
        let keyword = match op.kind {
            OpKind::Shorthand => return self.selection_set(op.set),
            OpKind::Query => "query",
            OpKind::Mutation => "mutation",
            OpKind::Subscription => "subscription",
        };
        self.word(keyword);
        if let Some(name) = op.name {
            self.word(name);
        }
        let mut vars: Vec<_> = self.doc.vars(op.vars).iter().collect();
        // an anonymous subscription goes out without its variables, like it always did
        if op.name.is_none() && matches!(op.kind, OpKind::Subscription) {
            vars.clear();
        }
        vars.sort_unstable_by(|a, b| a.name.cmp(b.name));
        if !vars.is_empty() {
            self.punct("(");
            for var in vars {
                self.punct("$");
                self.word(var.name);
                self.punct(":");
                self.ty(&var.ty);
                if let Some(default) = &var.default {
                    self.punct("=");
                    self.value(default);
                }
            }
            self.punct(")");
        }
        self.directives(self.doc.dirs(op.dirs), true);
        self.selection_set(op.set);
    }

    fn fragment(&mut self, frag: &doc::Frag<'a>) {
        self.word("fragment");
        self.word(frag.name);
        self.word("on");
        self.word(frag.cond);
        // a fragment's directives are sorted, their arguments aren't
        let mut dirs: Vec<Slot<&Dir<'a>, DIR_PAD>> =
            self.doc.dirs(frag.dirs).iter().map(Slot::new).collect();
        dirs.sort_unstable_by_key(|dir| dir.item.name);
        for dir in dirs {
            self.directive(dir.item, false);
        }
        self.selection_set(frag.set);
    }

    fn selection_set(&mut self, set: doc::Range) {
        let doc = self.doc;
        let mut sels: Vec<Slot<Sel, SEL_PAD>> =
            doc.set(set).iter().map(|&sel| Slot::new(sel)).collect();
        sels.sort_unstable_by(|a, b| match (&a.item, &b.item) {
            (Sel::Field(a), Sel::Field(b)) => doc.fields[*a as usize]
                .name
                .cmp(doc.fields[*b as usize].name),
            (Sel::Spread(a), Sel::Spread(b)) => doc.spreads[*a as usize]
                .name
                .cmp(doc.spreads[*b as usize].name),
            // spreads, then inline fragments, then fields
            (a, b) => sel_order(a).cmp(&sel_order(b)),
        });
        self.punct("{");
        for sel in sels {
            match sel.item {
                Sel::Field(i) => {
                    let field = &doc.fields[i as usize];
                    self.word(field.name);
                    self.arguments(doc.args(field.args), true);
                    self.directives(doc.dirs(field.dirs), true);
                    if !field.set.is_empty() {
                        self.selection_set(field.set);
                    }
                }
                Sel::Spread(i) => {
                    let spread = &doc.spreads[i as usize];
                    self.punct("...");
                    self.word(spread.name);
                    // left as written
                    for dir in doc.dirs(spread.dirs) {
                        self.directive(dir, false);
                    }
                }
                Sel::Inline(i) => {
                    let inline = &doc.inlines[i as usize];
                    self.punct("...");
                    if let Some(cond) = inline.cond {
                        self.word("on");
                        self.word(cond);
                    }
                    self.directives(doc.dirs(inline.dirs), true);
                    self.selection_set(inline.set);
                }
            }
        }
        self.punct("}");
    }

    fn directives(&mut self, dirs: &[Dir<'a>], sorted: bool) {
        let mut dirs: Vec<Slot<&Dir<'a>, DIR_PAD>> = dirs.iter().map(Slot::new).collect();
        if sorted {
            dirs.sort_unstable_by(|a, b| a.item.name.cmp(b.item.name));
        }
        for dir in dirs {
            self.directive(dir.item, sorted);
        }
    }

    fn directive(&mut self, dir: &Dir<'a>, sorted_args: bool) {
        self.punct("@");
        self.word(dir.name);
        self.arguments(self.doc.args(dir.args), sorted_args);
    }

    fn arguments(&mut self, args: &[Arg<'a>], sorted: bool) {
        if args.is_empty() {
            return;
        }
        let mut args: Vec<_> = args.iter().collect();
        if sorted {
            args.sort_unstable_by(|a, b| a.name.cmp(b.name));
        }
        self.punct("(");
        for arg in args {
            self.word(arg.name);
            self.punct(":");
            self.value(&arg.value);
        }
        self.punct(")");
    }

    fn ty(&mut self, ty: &Ty<'_>) {
        match ty {
            Ty::Named(name) => self.word(name),
            Ty::List(inner) => {
                self.punct("[");
                self.ty(inner);
                self.punct("]");
            }
            Ty::NonNull(inner) => {
                self.ty(inner);
                self.punct("!");
            }
        }
    }

    // literals blanked, the rest as written
    fn value(&mut self, value: &Value<'_>) {
        match value {
            Value::Var(name) => {
                self.punct("$");
                self.word(name);
            }
            Value::Int(_) => self.word("0"),
            Value::Float(_) => self.word("0"),
            Value::Str(_) => self.word("\"\""),
            Value::Bool(b) => self.word(if *b { "true" } else { "false" }),
            Value::Null => self.word("null"),
            Value::Enum(name) => self.word(name),
            Value::List(items) => {
                self.punct("[");
                for item in items {
                    self.value(item);
                }
                self.punct("]");
            }
            Value::Object(fields) => {
                self.punct("{");
                for (name, value) in fields {
                    self.word(name);
                    self.punct(":");
                    self.value(value);
                }
                self.punct("}");
            }
        }
    }
}

/// An item padded to the size of the graphql-tools node this SDK used to sort in its place.
/// Items that compare equal (two operations, two inline fragments, a repeated directive) come
/// out of `sort_unstable_by` in an order that depends on the sort routine, which std picks by
/// the element's size and whether it's `Copy`. Same size, not `Copy`: same order as before, so
/// the reported text doesn't change.
struct Slot<T, const PAD: usize> {
    item: T,
    _pad: [u8; PAD],
}

impl<T, const PAD: usize> Slot<T, PAD> {
    fn new(item: T) -> Self {
        Self {
            item,
            _pad: [0; PAD],
        }
    }
}

// `size_of` of graphql-tools 0.5's `Selection`, `Definition` and `Directive` (`String` text)
const SELECTION_SIZE: usize = 168;
const DEFINITION_SIZE: usize = 152;
const DIRECTIVE_SIZE: usize = 64;
const SEL_PAD: usize = SELECTION_SIZE - size_of::<Sel>();
const DEF_PAD: usize = DEFINITION_SIZE - size_of::<Def>();
const DIR_PAD: usize = DIRECTIVE_SIZE - size_of::<&Dir<'static>>();
const _: () = {
    assert!(size_of::<Slot<Sel, SEL_PAD>>() == SELECTION_SIZE);
    assert!(size_of::<Slot<Def, DEF_PAD>>() == DEFINITION_SIZE);
    assert!(size_of::<Slot<&Dir<'static>, DIR_PAD>>() == DIRECTIVE_SIZE);
};

fn sel_order(sel: &Sel) -> u8 {
    match sel {
        Sel::Spread(_) => 1,
        Sel::Inline(_) => 2,
        Sel::Field(_) => 3,
    }
}

/// Hashes a variables payload into `hasher`, with variable names sorted.
pub fn hash_graphql_variables(
    hasher: &mut Xxh3,
    variables: &HashMap<String, JsonValue>,
    include_values: bool,
) {
    let mut keys: Vec<&str> = variables.keys().map(String::as_str).collect();
    keys.sort_unstable();

    keys.len().hash(hasher);
    for key in keys {
        key.hash(hasher);
        if let Some(value) = variables.get(key) {
            hash_graphql_value(value, hasher, include_values);
        }
    }
}

/// Tag shared by every leaf when values are not included; see [`hash_graphql_variables`].
const SHAPE_LEAF_TAG: u8 = 0;

pub fn hash_graphql_value(value: &JsonValue, hasher: &mut Xxh3, include_values: bool) {
    match value.get_type() {
        JsonType::Null => 0u8.hash(hasher),
        JsonType::Boolean => {
            if !include_values {
                return SHAPE_LEAF_TAG.hash(hasher);
            }
            1u8.hash(hasher);
            value.as_bool().unwrap_or(false).hash(hasher);
        }
        JsonType::Number => {
            if !include_values {
                return SHAPE_LEAF_TAG.hash(hasher);
            }
            2u8.hash(hasher);
            if let Some(number) = value.as_i64() {
                0u8.hash(hasher);
                number.hash(hasher);
            } else if let Some(number) = value.as_u64() {
                1u8.hash(hasher);
                number.hash(hasher);
            } else if let Some(number) = value.as_f64() {
                2u8.hash(hasher);
                number.to_bits().hash(hasher);
            }
        }
        JsonType::String => {
            if !include_values {
                return SHAPE_LEAF_TAG.hash(hasher);
            }
            3u8.hash(hasher);
            value.as_str().unwrap_or_default().hash(hasher);
        }
        JsonType::Object => {
            let object = value.as_object();
            if !include_values && object.is_none_or(|object| object.is_empty()) {
                return SHAPE_LEAF_TAG.hash(hasher);
            }
            4u8.hash(hasher);
            if let Some(object) = object {
                object.len().hash(hasher);
                for (key, nested_value) in object.iter() {
                    key.hash(hasher);
                    hash_graphql_value(nested_value, hasher, include_values);
                }
            }
        }
        JsonType::Array => {
            let array = value.as_array();
            if !include_values && array.is_none_or(|array| array.is_empty()) {
                return SHAPE_LEAF_TAG.hash(hasher);
            }
            5u8.hash(hasher);
            if let Some(array) = array {
                let slice = array.as_slice();
                slice.len().hash(hasher);
                for item in slice {
                    hash_graphql_value(item, hasher, include_values);
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct ProcessedOperation {
    pub operation: String,
    pub hash: String,
    pub coordinates: Vec<String>,
}

pub struct OperationProcessor {
    cache: Cache<u64, Option<ProcessedOperation>>,
    pub(crate) process_variables_enabled: bool,
}

impl OperationProcessor {
    pub fn new(process_variables_enabled: bool) -> OperationProcessor {
        OperationProcessor {
            cache: Cache::new(1000),
            process_variables_enabled,
        }
    }

    fn cache_key(&self, operation_body: &str, maybe_variables: Option<&ReportVariables>) -> u64 {
        let mut hasher = Xxh3::default();
        hasher.write(operation_body.as_bytes());

        if let Some(variables) = maybe_variables {
            hash_graphql_variables(&mut hasher, variables, false);
        }

        hasher.finish()
    }

    pub fn process(
        &self,
        operation_body: &str,
        schema: &Schema,
        variables: Option<&ReportVariables>,
    ) -> Result<Option<ProcessedOperation>, String> {
        let variables = variables.filter(|_| self.process_variables_enabled);
        let key = self.cache_key(operation_body, variables);

        if self.cache.contains_key(&key) {
            let entry = self
                .cache
                .get(&key)
                .expect("Unable to acquire Cache in OperationProcessor.process");

            Ok(entry.clone())
        } else {
            let result = self.transform(operation_body, schema, key, variables)?;
            self.cache.insert(key, result.clone());
            Ok(result)
        }
    }

    fn transform(
        &self,
        operation: &str,
        schema: &Schema,
        cache_key: u64,
        variables: Option<&ReportVariables>,
    ) -> Result<Option<ProcessedOperation>, String> {
        let parsed = doc::parse(operation).map_err(|e| e.to_string())?;

        // only `query` ones, `{ __schema { ... } }` is reported like any other
        let is_introspection = parsed.ops.iter().any(|op| {
            op.kind == OpKind::Query
                && parsed.set(op.set).iter().any(|sel| match *sel {
                    Sel::Field(i) => {
                        matches!(parsed.fields[i as usize].name, "__schema" | "__type")
                    }
                    _ => false,
                })
        });
        if is_introspection {
            return Ok(None);
        }

        let schema_coordinates =
            collect_schema_coordinates(&parsed, schema, self.process_variables_enabled, variables)
                .map_err(|e| e.to_string())?;

        let printed = normalize_operation(&parsed);
        let hash = format!("{:x}", md5::compute(format!("{}_{}", printed, cache_key)));

        Ok(Some(ProcessedOperation {
            operation: printed,
            hash,
            coordinates: Vec::from_iter(schema_coordinates),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::schema::Schema;
    use graphql_tools::doc;

    use super::collect_schema_coordinates;

    const SCHEMA_SDL: &str = "
        type Query {
            project(selector: ProjectSelectorInput!): Project
            projectsByType(type: ProjectType!): [Project!]!
            projectsByTypes(types: [ ProjectType!]!): [Project!]!
            projects(filter: FilterInput, and: [FilterInput!]): [Project!]!
            projectsByMetadata(metadata: JSON): [Project!]!
        }

        type Mutation {
            deleteProject(selector: ProjectSelectorInput!): DeleteProjectPayload!
        }

        input ProjectSelectorInput {
            organization: ID!
            project: ID!
        }

        input FilterInput {
            type: ProjectType
            pagination: PaginationInput
            order: [ProjectOrderByInput!]
            metadata: JSON
        }

        input PaginationInput {
            limit: Int
            offset: Int
        }

        input ProjectOrderByInput {
            field: String!
            direction: OrderDirection
        }

        enum OrderDirection {
            ASC
            DESC
        }

        type ProjectSelector {
            organization: ID!
            project: ID!
        }

        type DeleteProjectPayload {
            selector: ProjectSelector!
            deletedProject: Project!
        }

        type Project {
            id: ID!
            cleanId: ID!
            name: String!
            type: ProjectType!
            buildUrl: String
            validationUrl: String
        }

        enum ProjectType {
            FEDERATION
            STITCHING
            SINGLE
        }

        scalar JSON
    ";

    #[test]
    fn basic_test() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();

        let document = doc::parse(
            "
            mutation deleteProjectOperation($selector: ProjectSelectorInput!) {
                deleteProject(selector: $selector) {
                    selector {
                        organization
                        project
                    }
                    deletedProject {
                        ...ProjectFields
                    }
                }
            }
            fragment ProjectFields on Project {
                id
                cleanId
                name
                type
            }
        ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Mutation.deleteProject",
            "Mutation.deleteProject.selector",
            "DeleteProjectPayload.selector",
            "ProjectSelector.organization",
            "ProjectSelector.project",
            "DeleteProjectPayload.deletedProject",
            "ID",
            "Project.id",
            "Project.cleanId",
            "Project.name",
            "Project.type",
            "ProjectType.FEDERATION",
            "ProjectType.STITCHING",
            "ProjectType.SINGLE",
            "ProjectSelectorInput.organization",
            "ProjectSelectorInput.project",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn entire_input() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query projects($filter: FilterInput) {
                projects(filter: $filter) {
                    name
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projects",
            "Query.projects.filter",
            "Project.name",
            "FilterInput.type",
            "ProjectType.FEDERATION",
            "ProjectType.STITCHING",
            "ProjectType.SINGLE",
            "FilterInput.pagination",
            "PaginationInput.limit",
            "Int",
            "PaginationInput.offset",
            "FilterInput.metadata",
            "FilterInput.order",
            "ProjectOrderByInput.field",
            "String",
            "ProjectOrderByInput.direction",
            "OrderDirection.ASC",
            "OrderDirection.DESC",
            "JSON",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn entire_input_list() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query projects($filter: FilterInput) {
                projects(and: $filter) {
                    name
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projects",
            "Query.projects.and",
            "Project.name",
            "FilterInput.type",
            "ProjectType.FEDERATION",
            "ProjectType.STITCHING",
            "ProjectType.SINGLE",
            "FilterInput.pagination",
            "FilterInput.metadata",
            "PaginationInput.limit",
            "Int",
            "PaginationInput.offset",
            "FilterInput.order",
            "ProjectOrderByInput.field",
            "String",
            "ProjectOrderByInput.direction",
            "OrderDirection.ASC",
            "OrderDirection.DESC",
            "JSON",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn entire_input_and_enum_value() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects($pagination: PaginationInput) {
                projects(and: { pagination: $pagination, type: FEDERATION }) {
                name
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projects",
            "Query.projects.and",
            "Query.projects.and!",
            "Project.name",
            "PaginationInput.limit",
            "Int",
            "PaginationInput.offset",
            "FilterInput.pagination",
            "FilterInput.type",
            "FilterInput.type!",
            "ProjectType.FEDERATION",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn enum_value_list() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects {
                projectsByTypes(types: [FEDERATION, STITCHING]) {
                name
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projectsByTypes",
            "Query.projectsByTypes.types",
            "Query.projectsByTypes.types!",
            "Project.name",
            "ProjectType.FEDERATION",
            "ProjectType.STITCHING",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn enums_and_scalars_input() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
        query getProjects($limit: Int!, $type: ProjectType!) {
            projects(filter: { pagination: { limit: $limit }, type: $type }) {
                id
            }
        }
        ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projects",
            "Query.projects.filter",
            "Query.projects.filter!",
            "Project.id",
            "Int",
            "ProjectType.FEDERATION",
            "ProjectType.STITCHING",
            "ProjectType.SINGLE",
            "FilterInput.pagination",
            "FilterInput.pagination!",
            "FilterInput.type",
            "PaginationInput.limit",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn hard_coded_scalars_input() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            {
                projects(filter: { pagination: { limit: 20 } }) {
                    id
                }
            }
        ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projects",
            "Query.projects.filter",
            "Query.projects.filter!",
            "Project.id",
            "FilterInput.pagination",
            "FilterInput.pagination!",
            "Int",
            "PaginationInput.limit",
            "PaginationInput.limit!",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn enum_values_object_field() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects($limit: Int!) {
                projects(filter: { pagination: { limit: $limit }, type: FEDERATION }) {
                    id
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projects",
            "Query.projects.filter",
            "Query.projects.filter!",
            "Project.id",
            "Int",
            "FilterInput.pagination",
            "FilterInput.pagination!",
            "FilterInput.type",
            "FilterInput.type!",
            "PaginationInput.limit",
            "ProjectType.FEDERATION",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn enum_list_inline() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects {
                projectsByTypes(types: [FEDERATION]) {
                    id
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projectsByTypes",
            "Query.projectsByTypes.types",
            "Query.projectsByTypes.types!",
            "Project.id",
            "ProjectType.FEDERATION",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn enum_list_variable() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document_inline = doc::parse(
            "
            query getProjects($types: [ProjectType!]!) {
                projectsByTypes(types: $types) {
                    id
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document_inline, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projectsByTypes",
            "Query.projectsByTypes.types",
            "Project.id",
            "ProjectType.FEDERATION",
            "ProjectType.STITCHING",
            "ProjectType.SINGLE",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn enum_values_argument() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects {
                projectsByType(type: FEDERATION) {
                    id
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projectsByType",
            "Query.projectsByType.type",
            "Query.projectsByType.type!",
            "Project.id",
            "ProjectType.FEDERATION",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn arguments() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects($limit: Int!, $type: ProjectType!) {
                projects(filter: { pagination: { limit: $limit }, type: $type }) {
                id
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projects",
            "Query.projects.filter",
            "Query.projects.filter!",
            "Project.id",
            "Int",
            "ProjectType.FEDERATION",
            "ProjectType.STITCHING",
            "ProjectType.SINGLE",
            "FilterInput.pagination",
            "FilterInput.pagination!",
            "FilterInput.type",
            "PaginationInput.limit",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn skips_argument_directives() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects($limit: Int!, $type: ProjectType!, $includeName: Boolean!) {
                projects(filter: { pagination: { limit: $limit }, type: $type }) {
                id
                ...NestedFragment
                }
            }

            fragment NestedFragment on Project {
                ...IncludeNameFragment @include(if: $includeName)
            }

            fragment IncludeNameFragment on Project {
                name
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projects",
            "Query.projects.filter",
            "Query.projects.filter!",
            "Project.id",
            "Project.name",
            "Int",
            "ProjectType.FEDERATION",
            "ProjectType.STITCHING",
            "ProjectType.SINGLE",
            "Boolean",
            "FilterInput.pagination",
            "FilterInput.pagination!",
            "FilterInput.type",
            "PaginationInput.limit",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn used_only_input_fields() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects($limit: Int!, $type: ProjectType!) {
                projects(filter: {
                    pagination: { limit: $limit },
                    type: $type
                }) {
                    id
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projects",
            "Query.projects.filter",
            "Query.projects.filter!",
            "Project.id",
            "Int",
            "ProjectType.FEDERATION",
            "ProjectType.STITCHING",
            "ProjectType.SINGLE",
            "FilterInput.pagination",
            "FilterInput.pagination!",
            "FilterInput.type",
            "PaginationInput.limit",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn input_object_mixed() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects($pagination: PaginationInput!, $type: ProjectType!) {
                projects(filter: { pagination: $pagination, type: $type }) {
                    id
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projects",
            "Query.projects.filter",
            "Query.projects.filter!",
            "Project.id",
            "PaginationInput.limit",
            "Int",
            "PaginationInput.offset",
            "ProjectType.FEDERATION",
            "ProjectType.STITCHING",
            "ProjectType.SINGLE",
            "FilterInput.pagination",
            "FilterInput.type",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn custom_scalar_as_argument_inlined() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects {
                projectsByMetadata(metadata: { key: { value: \"value\" } }) {
                    name
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projectsByMetadata",
            "Query.projectsByMetadata.metadata",
            "Query.projectsByMetadata.metadata!",
            "Project.name",
            "JSON",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn custom_scalar_as_argument_variable() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects($metadata: JSON) {
                projectsByMetadata(metadata: $metadata) {
                    name
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projectsByMetadata",
            "Query.projectsByMetadata.metadata",
            "Project.name",
            "JSON",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn custom_scalar_as_argument_variable_with_default() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects($metadata: JSON = { key: { value: \"value\" } }) {
                projectsByMetadata(metadata: $metadata) {
                    name
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projectsByMetadata",
            "Query.projectsByMetadata.metadata",
            "Query.projectsByMetadata.metadata!",
            "Project.name",
            "JSON",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn custom_scalar_as_input_field_inlined() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects {
                projects(filter: { metadata: { key: \"value\" } }) {
                    name
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projects",
            "Query.projects.filter",
            "Query.projects.filter!",
            "FilterInput.metadata",
            "FilterInput.metadata!",
            "Project.name",
            "JSON",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn custom_scalar_as_input_field_variable() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects($metadata: JSON) {
                projects(filter: { metadata: $metadata }) {
                    name
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projects",
            "Query.projects.filter",
            "Query.projects.filter!",
            "FilterInput.metadata",
            "Project.name",
            "JSON",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn custom_scalar_as_input_field_variable_with_default() {
        let schema = Schema::new(SCHEMA_SDL).unwrap();
        let document = doc::parse(
            "
            query getProjects($metadata: JSON = { key: { value: \"value\" } }) {
                projects(filter: { metadata: $metadata }) {
                    name
                }
            }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.projects",
            "Query.projects.filter",
            "Query.projects.filter!",
            "FilterInput.metadata",
            "FilterInput.metadata!",
            "Project.name",
            "JSON",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn primitive_field_with_arg_schema_coor() {
        let schema = Schema::new(
            "type Query {
            hello(message: String): String
        }",
        )
        .unwrap();
        let document = doc::parse(
            "
                query {
                hello(message: \"world\")
                }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec![
            "Query.hello",
            "Query.hello.message!",
            "Query.hello.message",
            "String",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn unused_variable_as_nullable_argument() {
        let schema = Schema::new(
            "
                    type Query {
                    random(a: String): String
                    }
                    ",
        )
        .unwrap();
        let document = doc::parse(
            "
        query Foo($a: String) {
          random(a: $a)
        }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec!["Query.random", "Query.random.a", "String"]
            .into_iter()
            .map(|s| s.to_string())
            .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn unused_nullable_input_field() {
        let schema = Schema::new(
            "
        type Query {
            random(a: A): String
        }
        input A {
            b: B
        }
        input B {
            c: C
        }
        input C {
            d: String
        }
            ",
        )
        .unwrap();
        let document = doc::parse(
            "
        query Foo {
          random(a: { b: null })
        }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec![
            "Query.random",
            "Query.random.a",
            "Query.random.a!",
            "A.b",
            "B.c",
            "C.d",
            "String",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn required_variable_as_input_field() {
        let schema = Schema::new(
            "
      type Query {
        random(a: A): String
      }
      input A {
        b: String
      }
            ",
        )
        .unwrap();
        let document = doc::parse(
            "
        query Foo($b:String! = \"b\") {
          random(a: { b: $b })
        }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec![
            "Query.random",
            "Query.random.a",
            "Query.random.a!",
            "A.b",
            "A.b!",
            "String",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn undefined_variable_as_input_field() {
        let schema = Schema::new(
            "
      type Query {
        random(a: A): String
      }
      input A {
        b: String
      }
            ",
        )
        .unwrap();
        let document = doc::parse(
            "
        query Foo($b: String!) {
          random(a: { b: $b })
        }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec![
            "Query.random",
            "Query.random.a",
            "Query.random.a!",
            "A.b",
            "String",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn deeply_nested_variables() {
        let schema = Schema::new(
            "
        type Query {
            random(a: A): String
        }
        input A {
            b: B
        }
        input B {
            c: C
        }
        input C {
            d: String
        }
            ",
        )
        .unwrap();
        let document = doc::parse(
            "
        query Random($a: A = { b: { c: { d: \"D\" } } }) {
          random(a: $a)
        }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec![
            "Query.random",
            "Query.random.a",
            "Query.random.a!",
            "A.b",
            "A.b!",
            "B.c",
            "B.c!",
            "C.d",
            "C.d!",
            "String",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn aliased_field() {
        let schema = Schema::new(
            "
        type Query {
            random(a: String): String
        }
        input C {
            d: String
        }
        ",
        )
        .unwrap();
        let document = doc::parse(
            "
        query Random($a: String= \"B\" ) {
          foo: random(a: $a )
        }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec![
            "Query.random",
            "Query.random.a",
            "Query.random.a!",
            "String",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn multiple_fields_with_mixed_nullability() {
        let schema = Schema::new(
            "
        type Query {
            random(a: String): String
        }
        input C {
            d: String
        }
        ",
        )
        .unwrap();
        let document = doc::parse(
            "
        query Random($a: String = null) {
          nullable: random(a: $a)
          nonnullable: random(a: \"B\")
        }
        ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec![
            "Query.random",
            "Query.random.a",
            "Query.random.a!",
            "String",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn nonnull_and_default_arguments() {
        let schema = Schema::new(
            "
        type Query {
            user(id: ID!, name: String): User
        }

        type User {
            id: ID!
            name: String
        }
        ",
        )
        .unwrap();
        let document = doc::parse(
            "
        query($id: ID! = \"123\") {
        user(id: $id) { name }
        }
        ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec![
            "User.name",
            "Query.user",
            "ID",
            "Query.user.id!",
            "Query.user.id",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn default_nullable_arguments() {
        let schema = Schema::new(
            "
        type Query {
            user(id: ID!, name: String): User
        }

        type User {
            id: ID!
            name: String
        }
        ",
        )
        .unwrap();
        let document = doc::parse(
            "
        query($name: String = \"John\") {
        user(id: \"fixed\", name: $name) { id }
        }
        ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec![
            "User.id",
            "Query.user",
            "ID",
            "Query.user.id!",
            "Query.user.id",
            "Query.user.name!",
            "Query.user.name",
            "String",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn non_null_no_default_arguments() {
        let schema = Schema::new(
            "
        type Query {
            user(id: ID!, name: String): User
        }

        type User {
            id: ID!
            name: String
        }
        ",
        )
        .unwrap();
        let document = doc::parse(
            "
        query($id: ID!) {
        user(id: $id) { name }
        }
        ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec!["User.name", "Query.user", "ID", "Query.user.id"]
            .into_iter()
            .map(|s| s.to_string())
            .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn fixed_arguments() {
        let schema = Schema::new(
            "
        type Query {
            user(id: ID!, name: String): User
        }

        type User {
            id: ID!
            name: String
        }
        ",
        )
        .unwrap();
        let document = doc::parse(
            "
        query($name: String) {
        user(id: \"fixed\", name: $name) { id }
        }
        ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec![
            "User.id",
            "Query.user",
            "ID",
            "Query.user.id!",
            "Query.user.id",
            "Query.user.name",
            "String",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn recursive_fragments() {
        let schema = Schema::new(
            "
        type Query {
            user(id: ID!): User
        }
        type User {
            id: ID!
            friends: [User!]!
        }
        ",
        )
        .unwrap();
        let document = doc::parse(
            "
        query UserQuery($id: ID!) {
            user(id: $id) {
                ...UserFragment
            }
        }
        fragment UserFragment on User {
            id
            friends {
                ...UserFragment
            }
        }
        ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();

        let expected = vec![
            "Query.user",
            "Query.user.id",
            "User.id",
            "User.friends",
            "ID",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn recursive_input_types() {
        let schema = Schema::new(
            "
        type Query {
            node(id: ID!): Node
        }

        type Mutation {
            createNode(input: NodeInput!): Node
        }
        input NodeInput {
            name: String!
            parent: NodeInput
        }
        type Node {
            id: ID!
            name: String!
            parent: Node
        }
        ",
        )
        .unwrap();
        let document = doc::parse(
            "
        mutation CreateNode($input: NodeInput!) {
          createNode(input: $input) {
            id
            name
          }
        }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec![
            "Mutation.createNode",
            "Mutation.createNode.input",
            "Node.id",
            "Node.name",
            "NodeInput.name",
            "NodeInput.parent",
            "String",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }

    #[test]
    fn recursive_null_input() {
        let schema = Schema::new(
            "
        type Query {
            someField(input: RecursiveInput!): SomeType
        }
        input RecursiveInput {
            field: String
            nested: RecursiveInput
        }
        type SomeType {
            id: ID!
        }
        ",
        )
        .unwrap();
        let document = doc::parse(
            "
        query MyQuery {
            someField(input: { nested: null }) { id }
        }
            ",
        )
        .unwrap();

        let schema_coordinates =
            collect_schema_coordinates(&document, &schema, false, None).unwrap();
        let expected = vec![
            "Query.someField",
            "Query.someField.input",
            "Query.someField.input!",
            "SomeType.id",
            "RecursiveInput.field",
            "RecursiveInput.nested",
            "String",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect::<HashSet<String>>();

        let extra: Vec<&String> = schema_coordinates.difference(&expected).collect();
        let missing: Vec<&String> = expected.difference(&schema_coordinates).collect();

        assert_eq!(extra.len(), 0, "Extra: {:?}", extra);
        assert_eq!(missing.len(), 0, "Missing: {:?}", missing);
    }
}

#[cfg(test)]
mod normalize_tests {
    use super::normalize_operation;
    use graphql_tools::doc;

    /// Selections that compare equal keep the order graphql-tools' sort left them in, the
    /// expected text is what the SDK reported before it moved off graphql-tools
    #[test]
    fn ties_keep_their_order() {
        let mut text = String::from("query Q @r @r(a: 1) @r(b: 2) { ");
        for i in (0..9).rev() {
            text.push_str(&format!(
                "... on T{} @r(x: {i}) @r @q {{ f{} }} g{} ...F{} ",
                i % 7,
                i % 5,
                i % 3,
                i % 4
            ));
        }
        text.push_str("} ");
        for i in 0..9 {
            text.push_str(&format!(
                "fragment F{} on T @r @r(a: 1) {{ x }} query Q{i} {{ a }} ",
                i % 4
            ));
        }
        assert_eq!(
            normalize_operation(&doc::parse(&text).unwrap()),
            "query Q@r@r(a:0)@r(b:0){...F0...F0...F0...F1...F1...F2...F2...F3...F3\
             ...on T4@q@r(x:0)@r{f4}...on T6@q@r(x:0)@r{f1}...on T0@q@r(x:0)@r{f2}\
             ...on T1@q@r(x:0)@r{f3}...on T0@q@r(x:0)@r{f0}...on T5@q@r(x:0)@r{f0}\
             ...on T3@q@r(x:0)@r{f3}...on T1@q@r(x:0)@r{f1}...on T2@q@r(x:0)@r{f2}\
             g0 g0 g0 g1 g1 g1 g2 g2 g2}query Q0{a}query Q1{a}query Q2{a}query Q3{a}\
             query Q4{a}query Q5{a}query Q6{a}query Q7{a}query Q8{a}\
             fragment F0 on T@r@r(a:0){x}fragment F0 on T@r@r(a:0){x}\
             fragment F0 on T@r@r(a:0){x}fragment F1 on T@r@r(a:0){x}\
             fragment F1 on T@r@r(a:0){x}fragment F2 on T@r@r(a:0){x}\
             fragment F2 on T@r@r(a:0){x}fragment F3 on T@r@r(a:0){x}\
             fragment F3 on T@r@r(a:0){x}"
        );
    }

    /// Made-up documents where items the sort treats as equal are past the small-sort sizes:
    /// same-named fields, inline fragments and same-named spreads in one selection set,
    /// repeated directives, and operations (which all compare equal), plus a few ordinary ones.
    /// The router's tests build the same documents and expect the same hashes.
    fn tie_documents() -> Vec<String> {
        let mut selections = String::from("query Q { ");
        for i in 0..30 {
            selections.push_str(&format!(
                "... on T{} {{ a{} }} f(x: $v{}) ...S @d(x: E{}) g ",
                i % 11,
                i % 7,
                i % 13,
                i % 5
            ));
        }
        selections.push('}');

        let mut directives = String::from("query Q { f");
        for i in 0..30 {
            directives.push_str(&format!(" @r(x: E{}) @q(y: $v{})", i % 9, i % 4));
        }
        directives.push_str(" } fragment F on T");
        for i in 0..25 {
            let name = if i % 3 == 0 { "s" } else { "r" };
            directives.push_str(&format!(" @{name}(x: E{})", (i * 7) % 25));
        }
        directives.push_str(" { x }");

        let mut operations = String::new();
        for i in 0..30 {
            operations.push_str(&format!(
                "query Q{} {{ a{} }} fragment F on T{} {{ b }} ",
                (i * 7) % 30,
                i % 3,
                i % 6
            ));
        }

        vec![
            selections,
            directives,
            operations,
            "{ b a }".to_string(),
            "query Q($b: Int = 3, $a: String) @z @a { f(y: 1, x: $a) { c b } ...F } fragment F on T { d }".to_string(),
            "mutation M { b a(x: 1) { c } }".to_string(),
        ]
    }

    /// md5 of the normalized text for each of `tie_documents`, the hash the router reports.
    /// Items that compare equal come out of `sort_unstable_by` in whatever order std's sort
    /// routine leaves them, so a toolchain or sort change can quietly change the reported text,
    /// and every operation in Hive would show up as new. If this fails, that's what happened.
    /// Don't just update the constants: changing the reported text is a deliberate decision.
    const TIE_HASHES: [&str; 6] = [
        "6190c55ac29504252076bbf74510b8b4",
        "be99802c66e9e820a0a503b7c66f0fcd",
        "4f05d49c8d661fad831fed21bf70ecb3",
        "3ee388cd4efda1ab84875c74433b1555",
        "124ca7cda9617b8f0b37c77ff55c38c7",
        "cc600e7dada8dc0aa03df421869c475b",
    ];

    #[test]
    fn pinned_hashes_for_tied_items() {
        let normalized: Vec<_> = tie_documents()
            .iter()
            .map(|text| normalize_operation(&doc::parse(text).unwrap()))
            .collect();
        for (text, expected) in normalized.iter().zip(TIE_HASHES) {
            assert_eq!(format!("{:x}", md5::compute(text)), expected, "{text}");
        }
        // the ordinary ones are short enough to check as text too
        assert_eq!(
            normalized[3..],
            [
                "{a b}",
                "query Q($a:String$b:Int=0)@a@z{...F f(x:$a y:0){b c}}fragment F on T{d}",
                "mutation M{a(x:0){c}b}",
            ]
        );
    }

    /// Literals blanked, aliases dropped, everything but fragment and spread directive
    /// arguments sorted
    #[test]
    fn blanks_and_sorts() {
        let text = r#"query A($b: Int = 3, $a: [String!] = ["x"]) @d(z: 1, a: "s") {
            b: hello(y: 1.5e3, x: -2) ...F @s(z: 1, a: 2) ... on T @i(b: true, a: null) { z y }
        }
        fragment F on T @b(z: 1, a: 2) @a { y x }"#;
        assert_eq!(
            normalize_operation(&doc::parse(text).unwrap()),
            "query A($a:[String!]=[\"\"]$b:Int=0)@d(a:\"\" z:0){...F@s(z:0 a:0)\
             ...on T@i(a:null b:true){y z}hello(x:0 y:0)}\
             fragment F on T@a@b(z:0 a:0){x y}"
        );
    }
}

#[cfg(test)]
mod variables_hashing_tests {
    use super::{hash_graphql_variables, ReportVariables};
    use std::hash::Hasher;
    use xxhash_rust::xxh3::Xxh3;

    fn variables(json: &str) -> ReportVariables {
        sonic_rs::from_str(json).unwrap()
    }

    fn hash(json: &str, include_values: bool) -> u64 {
        let mut hasher = Xxh3::new();
        hash_graphql_variables(&mut hasher, &variables(json), include_values);
        hasher.finish()
    }

    #[test]
    fn values_only_matter_when_included() {
        let a = r#"{ "a": { "x": 1, "tags": ["t"] }, "b": "s" }"#;
        let b = r#"{ "a": { "x": 2, "tags": ["u"] }, "b": "z" }"#;
        assert_eq!(hash(a, false), hash(b, false));
        assert_ne!(hash(a, true), hash(b, true));
    }

    #[test]
    fn shape_differences_always_matter() {
        let x = r#"{ "a": { "x": 1 } }"#;
        let y = r#"{ "a": { "y": 1 } }"#;
        let renamed = r#"{ "b": { "x": 1 } }"#;
        let nested = r#"{ "a": { "x": { "deeper": 1 } } }"#;
        let longer_list = r#"{ "a": { "x": [1, 2] } }"#;
        let list = r#"{ "a": { "x": [1] } }"#;
        for include_values in [false, true] {
            assert_ne!(hash(x, include_values), hash(y, include_values));
            assert_ne!(hash(x, include_values), hash(renamed, include_values));
            assert_ne!(hash(x, include_values), hash(nested, include_values));
            assert_ne!(
                hash(list, include_values),
                hash(longer_list, include_values)
            );
        }
    }

    /// As in the JS SDK's cache key, every leaf looks the same without values: scalars, `null`,
    /// and empty containers.
    #[test]
    fn leaves_are_indistinguishable_without_values() {
        let scalar = r#"{ "a": 1 }"#;
        let null = r#"{ "a": null }"#;
        let empty_object = r#"{ "a": {} }"#;
        let empty_list = r#"{ "a": [] }"#;
        assert_eq!(hash(scalar, false), hash(null, false));
        assert_eq!(hash(scalar, false), hash(empty_object, false));
        assert_eq!(hash(scalar, false), hash(empty_list, false));
        assert_ne!(hash(scalar, true), hash(null, true));
        assert_ne!(hash(scalar, true), hash(empty_object, true));
    }

    #[test]
    fn variable_order_does_not_matter() {
        let ab = r#"{ "a": 1, "b": 2 }"#;
        let ba = r#"{ "b": 2, "a": 1 }"#;
        assert_eq!(hash(ab, true), hash(ba, true));
        assert_eq!(hash(ab, false), hash(ba, false));
    }
}
