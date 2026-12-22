// One walk over the document, the same walk and the same events graphql-tools' visitor makes,
// with every rule run in the router's plan order at each event. That keeps errors in the
// same order. Rules keep the state they keep in graphql-tools, quirks included, since the
// errors have to match.
//
// Where graphql-tools reports out of a hash map (duplicate names, unused fragments, unused or
// undefined variables, variable positions) the order there is random, we report in document
// order.

use super::doc::{Def, Doc, OpKind, Range, Sel, Ty, Value};
use super::fmt::{positions, unquote, value_string, vars_in};
use super::overlap::Overlap;
use super::schema::{FieldDef, InputValue, Kind, Loc, Schema, TypeDef};
use crate::lex::FxMap;
use std::collections::HashSet;
use std::hash::Hash;

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub disable_int_value_range_validation: bool,
    pub max_depth: Option<MaxDepth>,
    pub max_directives: Option<usize>,
    /// `@defer` on: its rules run (the schema has to define `@defer` too)
    pub defer: bool,
    /// only with `defer`
    pub max_defers: Option<usize>,
    pub max_aliases: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct MaxDepth {
    pub n: usize,
    pub ignore_introspection: bool,
    pub flatten_fragments: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub message: String,
    /// (line, column), 1-based
    pub locations: Vec<(usize, usize)>,
    pub code: &'static str,
}

pub(crate) struct RawError {
    pub code: &'static str,
    pub message: String,
    pub offsets: Vec<u32>,
}

/// How deep an operation goes, a fragment spread and an inline fragment counting as a level
/// like a field. Everything after validation walks the operation one call per level, so a long
/// chain of fragments would run a worker out of stack.
const MAX_NESTING: usize = 256;

pub fn validate(schema: &Schema, doc: &Doc, opts: &Options) -> Vec<Error> {
    if let Err(Unwalkable::TooDeep) = walkable(doc) {
        return vec![Unwalkable::TooDeep.error()];
    }
    let mut v = Validator::new(schema, doc, opts);
    v.run();
    let offs: Vec<u32> = v
        .errors
        .iter()
        .flat_map(|e| e.offsets.iter().copied())
        .collect();
    let pos = positions(doc.src, &offs);
    let mut at = 0;
    v.errors
        .into_iter()
        .map(|e| {
            let n = e.offsets.len();
            at += n;
            Error {
                message: e.message,
                locations: pos[at - n..at].to_vec(),
                code: e.code,
            }
        })
        .collect()
}

/// Why the walks after validation can't go through an operation
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unwalkable {
    /// deeper than MAX_NESTING
    TooDeep,
    /// a fragment spreads itself, at some depth
    Cycle,
}

impl Unwalkable {
    pub fn error(self) -> Error {
        let (message, code) = match self {
            Unwalkable::TooDeep => ("Query depth limit exceeded.", "MAX_DEPTH_EXCEEDED"),
            Unwalkable::Cycle => (
                "Cannot spread a fragment within itself.",
                "NoFragmentsCycle",
            ),
        };
        Error {
            message: message.into(),
            locations: Vec::new(),
            code,
        }
    }
}

/// The checks the walks after validation rely on, cheap enough to run when validation itself
/// was skipped (a plugin can do that): no fragment cycle, at most MAX_NESTING levels
pub fn walkable(doc: &Doc) -> Result<(), Unwalkable> {
    let mut n = Nesting {
        doc,
        frags: doc
            .frags
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name, i as u32))
            .collect(),
        visited: FxMap::default(),
        cycle: false,
    };
    for &def in &doc.defs {
        let set = match def {
            Def::Op(i) => doc.ops[i as usize].set,
            Def::Frag(i) => doc.frags[i as usize].set,
        };
        n.set(set, 0)?;
    }
    if n.cycle {
        return Err(Unwalkable::Cycle);
    }
    Ok(())
}

struct Nesting<'d, 'a> {
    doc: &'d Doc<'a>,
    frags: FxMap<&'a str, u32>,
    visited: FxMap<&'a str, Visited>,
    /// A fragment spreads itself somewhere. The walk goes on after one, since an operation
    /// that is also too deep has to come out as `TooDeep`.
    cycle: bool,
}

impl<'a> Nesting<'_, 'a> {
    /// How many levels the set adds under `above` ones, Err once that passes MAX_NESTING.
    /// Stops as soon as it's too deep, so it never recurses more than MAX_NESTING levels itself.
    fn set(&mut self, r: Range, above: usize) -> Result<usize, Unwalkable> {
        if above > MAX_NESTING {
            return Err(Unwalkable::TooDeep);
        }
        let doc = self.doc;
        let mut deepest = 0;
        for &sel in doc.set(r) {
            let own = match sel {
                Sel::Field(i) => 1 + self.set(doc.fields[i as usize].set, above + 1)?,
                Sel::Inline(i) => 1 + self.set(doc.inlines[i as usize].set, above + 1)?,
                Sel::Spread(i) => 1 + self.spread(doc.spreads[i as usize].name, above + 1)?,
            };
            if above + own > MAX_NESTING {
                return Err(Unwalkable::TooDeep);
            }
            deepest = deepest.max(own);
        }
        Ok(deepest)
    }

    fn spread(&mut self, name: &'a str, above: usize) -> Result<usize, Unwalkable> {
        match self.visited.get(name) {
            Some(Visited::Counted(n)) => return Ok(*n),
            Some(Visited::Visiting) => {
                self.cycle = true;
                return Ok(0);
            }
            None => {}
        }
        let Some(&frag_index) = self.frags.get(name) else {
            return Ok(0);
        };
        self.visited.insert(name, Visited::Visiting);
        let n = self.set(self.doc.frags[frag_index as usize].set, above)?;
        self.visited.insert(name, Visited::Counted(n));
        Ok(n)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Scope<'d> {
    Op(Option<&'d str>),
    Frag(&'d str),
}

/// Up to this many keys a table is scanned, past it a hash map takes over
const SCAN: usize = 16;

/// Keys to values in the order first seen, so leave-document reports come out in document
/// order. A scan while there are few, a hash map once there are many (a client can send
/// thousands of operations, fragments or variables).
struct Table<K, V> {
    keys: Vec<K>,
    vals: Vec<V>,
    map: FxMap<K, usize>,
}

/// Names to values
type Names<'a, V> = Table<&'a str, V>;
/// Operations and fragments to values
type Scopes<'d, V> = Table<Scope<'d>, V>;

impl<K, V> Default for Table<K, V> {
    fn default() -> Self {
        Table {
            keys: Vec::new(),
            vals: Vec::new(),
            map: FxMap::default(),
        }
    }
}

impl<K: Copy + Eq + Hash, V> Table<K, V> {
    fn idx(&self, k: K) -> Option<usize> {
        if self.keys.len() <= SCAN {
            return self.keys.iter().position(|x| *x == k);
        }
        self.map.get(&k).copied()
    }

    fn get(&self, k: K) -> Option<&V> {
        self.idx(k).map(|i| &self.vals[i])
    }

    fn get_mut(&mut self, k: K) -> Option<&mut V> {
        self.idx(k).map(|i| &mut self.vals[i])
    }

    /// Adds a key that isn't there yet, gives back its spot
    fn push(&mut self, k: K, v: V) -> usize {
        let i = self.keys.len();
        self.keys.push(k);
        self.vals.push(v);
        if self.keys.len() <= SCAN {
            return i;
        }
        if self.map.is_empty() {
            self.map = self.keys.iter().enumerate().map(|(i, k)| (*k, i)).collect();
        } else {
            self.map.insert(k, i);
        }
        i
    }

    /// Adds it unless the key is there already: whether it was added
    fn insert(&mut self, k: K, v: V) -> bool {
        if self.idx(k).is_some() {
            return false;
        }
        self.push(k, v);
        true
    }

    fn iter(&self) -> impl Iterator<Item = (K, &V)> {
        self.keys.iter().copied().zip(&self.vals)
    }

    fn clear(&mut self) {
        self.keys.clear();
        self.vals.clear();
        self.map.clear();
    }
}

impl<K: Copy + Eq + Hash, V: Default> Table<K, V> {
    fn entry(&mut self, k: K) -> &mut V {
        let i = match self.idx(k) {
            Some(i) => i,
            None => self.push(k, V::default()),
        };
        &mut self.vals[i]
    }
}

enum ArgParent<'x> {
    Field(&'x str, &'x str),
    Directive(&'x str),
}

/// A variable used as an argument or inside an input value
#[derive(Clone, Copy)]
struct VarUsage<'x> {
    name: &'x str,
    /// The type the position expects
    expected: &'x Ty<'x>,
    position_has_default: bool,
    /// The OneOf input object the position is a field of
    one_of_parent: Option<&'x str>,
}

#[derive(Clone, Copy, Default)]
struct OutputType<'x> {
    id: Option<u32>,
    /// The field's type as the schema writes it, lists and non-nulls included
    written: Option<&'x Ty<'x>>,
}

struct InputPosition<'x> {
    /// The type expected there, as the schema writes it
    ty: Option<&'x Ty<'x>>,
    /// Its named type
    type_id: Option<u32>,
    has_default: bool,
}

enum Visited {
    Counted(usize),
    Visiting,
}

/// What the directive and alias limits count
#[derive(Clone, Copy)]
enum Counted {
    Directives,
    Aliases,
}

#[derive(Clone, Copy)]
enum Node {
    Op(u32),
    Frag(u32),
    Sel(Sel),
}

pub(crate) struct Validator<'x, 'a> {
    pub schema: &'x Schema<'x>,
    pub doc: &'x Doc<'a>,
    opts: &'x Options,
    /// fragments by name, the last definition wins like graphql-tools' map
    pub frags: FxMap<&'a str, u32>,
    pub errors: Vec<RawError>,

    /// The type of each field, fragment and operation the walk is in, innermost last
    output_types: Vec<OutputType<'x>>,
    /// The type each selection set the walk is in selects from
    parent_stack: Vec<Option<u32>>,
    /// Where each argument, variable default and value the walk is in goes, innermost last
    input_positions: Vec<InputPosition<'x>>,

    // UniqueOperationNames, UniqueFragmentNames
    op_names: Names<'a, u32>,
    frag_names: Names<'a, u32>,
    // NoUnusedFragments
    frags_in_use: Vec<&'a str>,
    cur_frag: Option<&'a str>,
    cur_frag_spreads: Vec<&'a str>,
    frag_spreads: FxMap<&'a str, Vec<&'a str>>,
    overlap: Overlap<'x, 'a>,
    // NoFragmentsCycle
    cycle_visited: HashSet<&'a str>,
    /// The operation or fragment the walk is in
    scope: Option<Scope<'a>>,
    /// Fragment spreads in each operation and fragment, in document order and with repeats.
    /// The variable rules follow them to find what a scope reaches.
    spreads: Scopes<'a, Vec<&'a str>>,
    // NoUnusedVariables and NoUndefinedVariables
    defined: Table<Option<&'a str>, Vec<&'a str>>,
    used: Scopes<'a, Vec<&'a str>>,
    // UniqueVariableNames
    var_names: Names<'a, u32>,
    // UniqueArgumentNames and UniqueInputFieldNames, cleared for each list they check
    argument_counts: Names<'a, usize>,
    input_field_names: Names<'a, ()>,
    // KnownDirectives
    location: Option<Loc>,
    // KnownArgumentNames
    known_args: Option<(ArgParent<'x>, &'x [InputValue<'x>])>,
    // VariablesInAllowedPosition
    var_usages: Scopes<'a, Vec<VarUsage<'x>>>,
    var_defs_by_scope: Scopes<'a, Vec<u32>>,
    // DeferDirectiveOnRootField, DeferInSubscriptionRule, DeferDirectiveLabel
    defer_checked: HashSet<&'a str>,
    defer_walked: HashSet<(&'a str, bool)>,
    defer_labels: FxMap<String, u32>,
}

impl<'x, 'a> Validator<'x, 'a> {
    fn new(schema: &'x Schema<'x>, doc: &'x Doc<'a>, opts: &'x Options) -> Self {
        let mut frags = FxMap::default();
        for (i, f) in doc.frags.iter().enumerate() {
            frags.insert(f.name, i as u32);
        }
        Validator {
            schema,
            doc,
            opts,
            frags,
            errors: Vec::new(),
            output_types: Vec::new(),
            parent_stack: Vec::new(),
            input_positions: Vec::new(),
            op_names: Names::default(),
            frag_names: Names::default(),
            frags_in_use: Vec::new(),
            cur_frag: None,
            cur_frag_spreads: Vec::new(),
            frag_spreads: FxMap::default(),
            overlap: Overlap::default(),
            cycle_visited: HashSet::new(),
            scope: None,
            spreads: Scopes::default(),
            defined: Table::default(),
            used: Scopes::default(),
            var_names: Names::default(),
            argument_counts: Names::default(),
            input_field_names: Names::default(),
            location: None,
            known_args: None,
            var_usages: Scopes::default(),
            var_defs_by_scope: Scopes::default(),
            defer_checked: HashSet::new(),
            defer_walked: HashSet::new(),
            defer_labels: FxMap::default(),
        }
    }

    pub fn err(&mut self, code: &'static str, message: String, offsets: Vec<u32>) {
        self.errors.push(RawError {
            code,
            message,
            offsets,
        });
    }

    fn output_type(&self) -> Option<&'x TypeDef<'x>> {
        self.schema.ty(self.output_types.last().and_then(|t| t.id))
    }
    /// The type as written on the field the walk is in, nothing in a fragment
    fn output_written_type(&self) -> Option<&'x Ty<'x>> {
        self.output_types.last().and_then(|t| t.written)
    }
    fn push_output(&mut self, id: Option<u32>, written: Option<&'x Ty<'x>>) {
        self.output_types.push(OutputType { id, written });
    }
    fn parent_type(&self) -> Option<&'x TypeDef<'x>> {
        self.schema.ty(self.parent_stack.last().copied().flatten())
    }
    fn expected_input(&self) -> Option<&'x Ty<'x>> {
        self.input_positions.last().and_then(|p| p.ty)
    }
    fn expected_input_type(&self) -> Option<&'x TypeDef<'x>> {
        self.schema
            .ty(self.input_positions.last().and_then(|p| p.type_id))
    }
    /// The position around the current one. Inside a list that's the list itself, so it names
    /// the list's item type, the same as graphql-tools' `parent_input_type`.
    fn parent_input(&self) -> Option<&InputPosition<'x>> {
        self.input_positions.iter().rev().nth(1)
    }
    fn push_in(&mut self, ty: Option<&'x Ty<'x>>, has_default: bool) {
        self.input_positions.push(InputPosition {
            ty,
            type_id: ty.and_then(|t| self.schema.type_id(t.inner())),
            has_default,
        });
    }
    fn pop_in(&mut self) {
        self.input_positions.pop();
    }

    // ---- the walk, graphql-tools' visit_document ----

    fn run(&mut self) {
        let doc = self.doc;
        self.enter_document();
        for &def in &doc.defs {
            match def {
                Def::Op(i) => {
                    let op = &doc.ops[i as usize];
                    let root = match op.kind {
                        OpKind::Query | OpKind::Shorthand => self.schema.query,
                        OpKind::Mutation => self.schema.mutation,
                        OpKind::Subscription => self.schema.subscription,
                    };
                    self.push_output(root, None);
                    self.enter_op(i);
                    self.directives(op.dirs);
                    for var_index in op.vars.start..op.vars.end {
                        let var = &doc.vars[var_index as usize];
                        self.push_in(Some(&var.ty), false);
                        self.enter_var_def(var_index);
                        if let Some(default) = &var.default {
                            self.value(default);
                        }
                        self.pop_in();
                    }
                    self.selection_set(op.set);
                    self.leave_op();
                }
                Def::Frag(i) => {
                    let f = &doc.frags[i as usize];
                    self.push_output(self.schema.type_id(f.cond), None);
                    self.enter_frag(i);
                    self.directives(f.dirs);
                    self.selection_set(f.set);
                    self.leave_frag();
                }
            }
            self.output_types.pop();
        }
        self.leave_document();
    }

    fn directives(&mut self, r: Range) {
        let doc = self.doc;
        for dir_index in r.start..r.end {
            let dir = &doc.dirs[dir_index as usize];
            let defs = self
                .schema
                .directive_by_name(dir.name)
                .map(|x| x.args.as_slice());
            self.enter_directive(dir_index);
            self.arguments(defs, dir.args);
            self.known_args = None;
        }
    }

    fn arguments(&mut self, defs: Option<&'x [InputValue<'x>]>, r: Range) {
        let doc = self.doc;
        for arg in doc.args(r) {
            let def = defs.and_then(|defs| defs.iter().find(|a| a.name == arg.name));
            self.push_in(def.map(|a| &a.ty), def.is_some_and(|a| a.has_default));
            self.enter_argument(arg.name, &arg.value);
            self.value(&arg.value);
            self.pop_in();
        }
    }

    fn value(&mut self, v: &'x Value<'a>) {
        match v {
            Value::Null => self.enter_null(),
            Value::Var(name) => self.enter_variable(name),
            Value::List(items) => {
                self.enter_list(v);
                let item = self.expected_input().and_then(|t| match t {
                    Ty::NonNull(t) => match &**t {
                        Ty::List(t) => Some(&**t),
                        _ => None,
                    },
                    Ty::List(t) => Some(&**t),
                    _ => None,
                });
                self.push_in(item, false);
                for i in items {
                    self.value(i);
                }
                self.pop_in();
            }
            Value::Object(fields) => {
                self.enter_object(v, fields);
                for (k, val) in fields {
                    let field = self
                        .expected_input()
                        .and_then(|t| self.schema.type_by_name(t.inner()))
                        .and_then(|t| t.input_field(k));
                    self.push_in(field.map(|f| &f.ty), field.is_some_and(|f| f.has_default));
                    self.value(val);
                    self.pop_in();
                }
            }
            _ => self.check_value(v),
        }
    }

    fn selection_set(&mut self, r: Range) {
        let parent = self.output_types.last().and_then(|t| t.id);
        self.parent_stack.push(parent);
        self.enter_selection_set(r);
        let doc = self.doc;
        for &sel in doc.set(r) {
            self.selection(sel);
        }
        self.parent_stack.pop();
    }

    fn selection(&mut self, sel: Sel) {
        let doc = self.doc;
        match sel {
            Sel::Field(i) => {
                let f = &doc.fields[i as usize];
                let def = self.parent_type().and_then(|t| t.field(f.name));
                self.push_output(
                    def.and_then(|def| self.schema.type_id(def.ty.inner())),
                    def.map(|def| &def.ty),
                );
                self.enter_field(i, def);
                self.arguments(def.map(|def| def.args.as_slice()), f.args);
                self.directives(f.dirs);
                self.selection_set(f.set);
                self.known_args = None;
                self.location = None;
                self.output_types.pop();
            }
            Sel::Spread(i) => {
                self.enter_spread(i);
                self.directives(doc.spreads[i as usize].dirs);
                self.location = None;
            }
            Sel::Inline(i) => {
                let fragment = &doc.inlines[i as usize];
                // without a condition the fragment stays on the type around it
                let output = match fragment.cond {
                    Some(c) => OutputType {
                        id: self.schema.type_id(c),
                        written: None,
                    },
                    None => self.output_types.last().copied().unwrap_or_default(),
                };
                self.output_types.push(output);
                self.enter_inline(i);
                self.directives(fragment.dirs);
                self.selection_set(fragment.set);
                self.location = None;
                self.output_types.pop();
            }
        }
    }

    // ---- events ----

    fn enter_document(&mut self) {
        let doc = self.doc;
        // LoneAnonymousOperation
        if doc.ops.len() > 1 {
            for &def in &doc.defs {
                let Def::Op(i) = def else { continue };
                let op = &doc.ops[i as usize];
                let locs = match op.kind {
                    OpKind::Shorthand => vec![],
                    _ if op.name.is_none() => vec![op.pos],
                    _ => continue,
                };
                self.err(
                    "LoneAnonymousOperation",
                    "This anonymous operation must be the only defined operation.".into(),
                    locs,
                );
            }
        }
        if let Some(cfg) = self.opts.max_depth.clone() {
            self.max_depth(&cfg);
        }
        if let Some(n) = self.opts.max_directives {
            self.max_count(
                n,
                "MAX_DIRECTIVES_EXCEEDED",
                "Directives limit exceeded.",
                Counted::Directives,
            );
        }
        if self.opts.defer {
            if let Some(n) = self.opts.max_defers {
                self.max_defers(n);
            }
        }
        if let Some(n) = self.opts.max_aliases {
            self.max_count(
                n,
                "MAX_ALIASES_EXCEEDED",
                "Aliases limit exceeded.",
                Counted::Aliases,
            );
        }
    }

    fn leave_document(&mut self) {
        // UniqueOperationNames, UniqueFragmentNames
        let op_names = std::mem::take(&mut self.op_names);
        for (name, &n) in op_names.iter() {
            if n > 1 {
                let msg = format!("There can be only one operation named \"{name}\".");
                self.err("UniqueOperationNames", msg, vec![]);
            }
        }
        let frag_names = std::mem::take(&mut self.frag_names);
        for (name, &n) in frag_names.iter() {
            if n > 1 {
                let msg = format!("There can be only one fragment named \"{name}\".");
                self.err("UniqueFragmentNames", msg, vec![]);
            }
        }
        self.no_unused_fragments();
        self.unused_and_undefined_variables();
        self.variables_in_allowed_position();
    }

    fn enter_op(&mut self, i: u32) {
        let doc = self.doc;
        let op = &doc.ops[i as usize];
        if let Some(name) = op.name {
            *self.op_names.entry(name) += 1;
        }
        if op.kind == OpKind::Subscription {
            self.single_field_subscription(i);
            // FieldsOnCorrectType
            for &sel in doc.set(op.set) {
                let Sel::Field(f) = sel else { continue };
                if doc.fields[f as usize].name == "__typename" {
                    self.err(
                        "FieldsOnCorrectType",
                        "`__typename` may not be included as a root field in a subscription operation".into(),
                        vec![op.pos],
                    );
                }
            }
        }
        self.scope = Some(Scope::Op(op.name));
        self.defined.entry(op.name).clear();
        self.var_names.clear();
        self.location = Some(match op.kind {
            OpKind::Mutation => Loc::Mutation,
            OpKind::Subscription => Loc::Subscription,
            _ => Loc::Query,
        });
        self.unique_directives(op.dirs);
        if self.opts.defer {
            self.defer_on_root(i);
            if op.kind == OpKind::Subscription {
                self.defer_in_subscription(op.set, true);
            }
        }
    }

    fn leave_op(&mut self) {
        self.location = None;
    }

    fn enter_frag(&mut self, i: u32) {
        let f = &self.doc.frags[i as usize];
        match self.schema.type_by_name(f.cond) {
            None if !f.cond.starts_with("__") => {
                let msg = format!("Unknown type \"{}\".", f.cond);
                self.err("KnownTypeNames", msg, vec![f.pos]);
            }
            Some(t) if !t.is_composite() => {
                let msg = format!(
                    "Fragment \"{}\" cannot condition on non composite type \"{}\".",
                    f.name, f.cond
                );
                self.err("FragmentsOnCompositeTypes", msg, vec![f.pos]);
            }
            _ => {}
        }
        *self.frag_names.entry(f.name) += 1;
        self.cur_frag = Some(f.name);
        self.cur_frag_spreads.clear();
        self.no_fragments_cycle(i);
        self.scope = Some(Scope::Frag(f.name));
        self.location = Some(Loc::FragmentDefinition);
        self.unique_directives(f.dirs);
    }

    fn leave_frag(&mut self) {
        if let Some(name) = self.cur_frag.take() {
            self.frag_spreads
                .insert(name, std::mem::take(&mut self.cur_frag_spreads));
        }
        self.location = None;
    }

    fn enter_var_def(&mut self, var_index: u32) {
        let var = &self.doc.vars[var_index as usize];
        let base = var.ty.inner();
        match self.schema.type_by_name(base) {
            None if !base.starts_with("__") => {
                self.err(
                    "KnownTypeNames",
                    format!("Unknown type \"{base}\"."),
                    vec![var.pos],
                );
            }
            Some(t) if !t.is_input() => {
                let msg = format!(
                    "Variable \"${}\" cannot be non-input type \"{}\".",
                    var.name, var.ty
                );
                self.err("VariablesAreInputTypes", msg, vec![var.pos]);
            }
            _ => {}
        }
        match self.var_names.get(var.name) {
            Some(&first) => {
                let msg = format!("There can only be one variable named \"${}\".", var.name);
                self.err("UniqueVariableNames", msg, vec![first, var.pos]);
            }
            None => {
                self.var_names.insert(var.name, var.pos);
                // the operation's own, once each (a second one is the error above)
                if let Some(Scope::Op(name)) = self.scope {
                    if let Some(vars) = self.defined.get_mut(name) {
                        vars.push(var.name);
                    }
                }
            }
        }
        if let Some(scope) = self.scope {
            self.var_defs_by_scope.entry(scope).push(var_index);
        }
    }

    fn enter_directive(&mut self, dir_index: u32) {
        let s = self.schema;
        let dir = &self.doc.dirs[dir_index as usize];
        // An unknown directive leaves `known_args` alone, so on a field its arguments are
        // checked against the field's: `{ f(a: 1) @nope(b: 2) }` reports an unknown argument
        // "b" on the field. graphql-tools does the same, so the errors match.
        if let Some(def) = s.directive_by_name(dir.name) {
            self.known_args = Some((ArgParent::Directive(def.name), &def.args));
        }
        self.unique_arguments(dir.args, dir.pos);
        let def = s.directive(dir.name);
        if let Some(def) = def {
            let owner = format_args!("Directive \"@{}\"", dir.name);
            self.missing_required(owner, &def.args, dir.args, dir.pos);
        }
        match def {
            Some(def) => {
                if let Some(loc) = self.location {
                    if def.locations & loc.bit() == 0 {
                        let msg = format!(
                            "Directive \"@{}\" may not be used on {}",
                            dir.name,
                            loc.as_str()
                        );
                        self.err("KnownDirectives", msg, vec![dir.pos]);
                    }
                }
            }
            None => {
                let msg = format!("Unknown directive \"@{}\".", dir.name);
                self.err("KnownDirectives", msg, vec![dir.pos]);
            }
        }
        if self.opts.defer && dir.name == "defer" {
            self.defer_label(dir_index);
        }
    }

    fn enter_argument(&mut self, name: &'a str, value: &Value<'a>) {
        if let Some(scope) = self.scope {
            let used = self.used.entry(scope);
            vars_in(value, used);
        }
        let Some((parent, args)) = &self.known_args else {
            return;
        };
        if args.iter().any(|a| a.name == name) {
            return;
        }
        let msg = match parent {
            ArgParent::Field(field, ty) => {
                format!("Unknown argument \"{name}\" on field \"{ty}.{field}\".")
            }
            ArgParent::Directive(dir) => {
                format!("Unknown argument \"{name}\" on directive \"@{dir}\".")
            }
        };
        self.err("KnownArgumentNames", msg, vec![]);
    }

    fn enter_selection_set(&mut self, r: Range) {
        if r.is_empty() {
            return;
        }
        let parent = self.parent_stack.last().copied().flatten();
        let mut overlap = std::mem::take(&mut self.overlap);
        overlap.within(self, parent, r);
        self.overlap = overlap;
    }

    fn enter_field(&mut self, i: u32, def: Option<&'x FieldDef<'x>>) {
        let doc = self.doc;
        let f = &doc.fields[i as usize];
        // LeafFieldSelections
        if let (Some(t), Some(lit)) = (self.output_type(), self.output_written_type()) {
            let n = f.set.end - f.set.start;
            if t.is_leaf() && n > 0 {
                let msg = format!(
                    "Field \"{}\" must not have a selection since type \"{}\" has no subfields.",
                    f.name, lit
                );
                self.err("LeafFieldSelections", msg, vec![f.pos]);
            } else if !t.is_leaf() && n == 0 {
                let msg = format!(
                    "Field \"{}\" of type \"{}\" must have a selection of subfields. Did you mean \"{} {{ ... }}\"?",
                    f.name, lit, f.name
                );
                self.err("LeafFieldSelections", msg, vec![f.pos]);
            }
        }
        let parent = self.parent_type();
        // FieldsOnCorrectType
        if let Some(p) = parent {
            // the meta fields: `__typename` anywhere, `__schema` / `__type` on the query type.
            // Any other `__` name is unknown like the rest
            let meta = f.name == "__typename"
                || matches!(f.name, "__schema" | "__type")
                    && self
                        .schema
                        .ty(self.schema.query)
                        .is_some_and(|q| q.name == p.name);
            if !meta && def.is_none() {
                let msg = format!("Cannot query field \"{}\" on type \"{}\".", f.name, p.name);
                self.err("FieldsOnCorrectType", msg, vec![f.pos]);
            }
        }
        if let (Some(p), Some(def)) = (parent, def) {
            self.known_args = Some((ArgParent::Field(def.name, p.name), &def.args));
        }
        self.unique_arguments(f.args, f.pos);
        if let Some(def) = def {
            let owner = format_args!("Field \"{}\"", f.name);
            self.missing_required(owner, &def.args, f.args, f.pos);
        }
        self.location = Some(Loc::Field);
        self.unique_directives(f.dirs);
    }

    fn enter_spread(&mut self, i: u32) {
        let doc = self.doc;
        let sp = &doc.spreads[i as usize];
        let frag = self.frags.get(sp.name).copied();
        if frag.is_none() {
            let msg = format!("Unknown fragment \"{}\".", sp.name);
            self.err("KnownFragmentNames", msg, vec![sp.pos]);
        }
        if self.cur_frag.is_some() {
            self.cur_frag_spreads.push(sp.name);
        } else {
            self.frags_in_use.push(sp.name);
        }
        // PossibleFragmentSpreads
        if let Some(frag_index) = frag {
            let fragment = &doc.frags[frag_index as usize];
            if let (Some(fragment_type), Some(parent_type)) =
                (self.schema.type_by_name(fragment.cond), self.parent_type())
            {
                if fragment_type.is_composite()
                    && parent_type.is_composite()
                    && !self.schema.overlap(fragment_type, parent_type)
                {
                    let msg = format!(
                        "Fragment \"{}\" cannot be spread here as objects of type \"{}\" can never be of type \"{}\".",
                        fragment.name, parent_type.name, fragment.cond
                    );
                    self.err("PossibleFragmentSpreads", msg, vec![]);
                }
            }
        }
        if let Some(scope) = self.scope {
            // repeats are fine, the walks skip a fragment they have seen
            self.spreads.entry(scope).push(sp.name);
        }
        self.location = Some(Loc::FragmentSpread);
        self.unique_directives(sp.dirs);
    }

    fn enter_inline(&mut self, i: u32) {
        let fragment = &self.doc.inlines[i as usize];
        if let Some(c) = fragment.cond {
            match self.schema.type_by_name(c) {
                None if !c.starts_with("__") => {
                    self.err(
                        "KnownTypeNames",
                        format!("Unknown type \"{c}\"."),
                        vec![fragment.pos],
                    );
                }
                Some(t) if !t.is_composite() => {
                    let msg = format!("Fragment cannot condition on non composite type \"{c}\".");
                    self.err("FragmentsOnCompositeTypes", msg, vec![fragment.pos]);
                }
                _ => {}
            }
        }
        if let (Some(fragment_type), Some(parent_type)) = (self.output_type(), self.parent_type()) {
            if fragment_type.is_composite()
                && parent_type.is_composite()
                && !self.schema.overlap(fragment_type, parent_type)
            {
                let msg = format!(
                    "Fragment cannot be spread here as objects of type \"{}\" can never be of type \"{}\".",
                    parent_type.name, fragment_type.name
                );
                self.err("PossibleFragmentSpreads", msg, vec![]);
            }
        }
        self.location = Some(Loc::InlineFragment);
        self.unique_directives(fragment.dirs);
    }

    // ValuesOfCorrectType for null
    fn enter_null(&mut self) {
        if let Some(t) = self.expected_input() {
            if t.is_non_null() {
                let msg = format!("Expected value of type \"{t}\", found null");
                self.err("ValuesOfCorrectType", msg, vec![]);
            }
        }
    }

    fn enter_list(&mut self, v: &Value) {
        let Some(t) = self.expected_input() else {
            return;
        };
        let nullable = match t {
            Ty::NonNull(t) => &**t,
            t => t,
        };
        if !nullable.is_list() {
            self.check_value(v);
        }
    }

    fn enter_object(&mut self, v: &Value, fields: &[(&'a str, Value<'a>)]) {
        let t = self
            .expected_input_type()
            .filter(|t| t.kind == Kind::InputObject);
        match t {
            Some(t) => {
                for f in &t.input_fields {
                    if f.is_required() && !fields.iter().any(|(k, _)| *k == f.name) {
                        let msg = format!(
                            "Field \"{}.{}\" of required type \"{}\" was not provided.",
                            t.name, f.name, f.ty
                        );
                        self.err("ValuesOfCorrectType", msg, vec![]);
                    }
                }
                for (k, _) in fields {
                    if !t.input_fields.iter().any(|f| f.name == *k) {
                        let msg = format!("Field \"{}\" is not defined by type \"{}\".", k, t.name);
                        self.err("ValuesOfCorrectType", msg, vec![]);
                    }
                }
                if t.one_of {
                    match fields {
                        [(k, Value::Null)] => {
                            let msg = format!("Field \"{}.{}\" must be non-null.", t.name, k);
                            self.err("ValuesOfCorrectType", msg, vec![]);
                        }
                        [_] => {}
                        _ => {
                            let msg = format!(
                                "OneOf Input Object \"{}\" must specify exactly one key.",
                                t.name
                            );
                            self.err("ValuesOfCorrectType", msg, vec![]);
                        }
                    }
                }
            }
            None if self.expected_input().is_some() => self.check_value(v),
            None => {}
        }
        // UniqueInputFieldNames
        if fields.len() < 2 {
            return;
        }
        let mut seen = std::mem::take(&mut self.input_field_names);
        seen.clear();
        for (k, _) in fields {
            if !seen.insert(*k, ()) {
                let msg = format!("There can be only one input field named \"{k}\".");
                self.err("UniqueInputFieldNames", msg, vec![]);
            }
        }
        self.input_field_names = seen;
    }

    // ValuesOfCorrectType's validate_value
    fn check_value(&mut self, v: &Value) {
        const CODE: &str = "ValuesOfCorrectType";
        let Some(lit) = self.expected_input() else {
            return;
        };
        let named = lit.inner();
        let Some(t) = self.schema.type_by_name(named) else {
            return;
        };
        if !t.is_leaf() {
            let msg = format!(
                "Expected value of type \"{named}\", found {}.",
                value_string(v)
            );
            self.err(CODE, msg, vec![]);
        }
        match t.kind {
            Kind::Scalar => match (t.name, v) {
                ("Int", Value::Int(n))
                    if !self.opts.disable_int_value_range_validation
                        && i32::try_from(*n).is_err() =>
                {
                    let msg = format!(
                        "Int cannot represent non 32-bit signed integer value: {}",
                        value_string(v)
                    );
                    self.err(CODE, msg, vec![]);
                }
                ("Int", Value::Int(_))
                | ("ID", Value::Int(_) | Value::Str(_))
                | ("Float", Value::Int(_) | Value::Float(_))
                | ("Boolean", Value::Bool(_))
                | ("String", Value::Str(_)) => {}
                ("String" | "Int" | "Float" | "Boolean" | "ID", _) => {
                    let msg = format!(
                        "Expected value of type \"{}\", found {}.",
                        t.name,
                        value_string(v)
                    );
                    self.err(CODE, msg, vec![]);
                }
                _ => {}
            },
            Kind::Enum => match v {
                Value::Enum(e) => {
                    if !t.enum_values.iter().any(|x| &**x == *e) {
                        let msg = format!("Value \"{}\" does not exist in \"{}\" enum.", e, t.name);
                        self.err(CODE, msg, vec![]);
                    }
                }
                _ => {
                    let msg = format!(
                        "Enum \"{}\" cannot represent non-enum value: {}",
                        t.name,
                        value_string(v)
                    );
                    self.err(CODE, msg, vec![]);
                }
            },
            _ => {}
        }
    }

    // VariablesInAllowedPosition
    fn enter_variable(&mut self, name: &'x str) {
        let (Some(scope), Some(expected)) = (self.scope, self.expected_input()) else {
            return;
        };
        let usage = VarUsage {
            name,
            expected,
            position_has_default: self.input_positions.last().is_some_and(|p| p.has_default),
            one_of_parent: self
                .schema
                .ty(self.parent_input().and_then(|p| p.type_id))
                .filter(|t| t.one_of)
                .map(|t| t.name),
        };
        self.var_usages.entry(scope).push(usage);
    }

    // ---- rules with more to them ----

    /// ProvidedRequiredArguments for a field or a directive, `owner` names it
    fn missing_required(
        &mut self,
        owner: std::fmt::Arguments<'_>,
        defs: &[InputValue<'_>],
        args: Range,
        pos: u32,
    ) {
        let given = self.doc.args(args);
        for missing in defs
            .iter()
            .filter(|a| a.is_required() && !given.iter().any(|x| x.name == a.name))
        {
            let msg = format!(
                "{owner} argument \"{}\" of type \"{}\" is required, but it was not provided.",
                missing.name, missing.ty
            );
            self.err("ProvidedRequiredArguments", msg, vec![pos]);
        }
    }

    /// Counts each name, then reports the repeated ones in the order first seen
    fn unique_arguments(&mut self, r: Range, pos: u32) {
        let args = self.doc.args(r);
        if args.len() < 2 {
            return;
        }
        let mut counts = std::mem::take(&mut self.argument_counts);
        counts.clear();
        for a in args {
            *counts.entry(a.name) += 1;
        }
        for (name, &n) in counts.iter().filter(|(_, &n)| n > 1) {
            let msg = format!("There can be only one argument named \"{name}\".");
            self.err("UniqueArgumentNames", msg, vec![pos; n]);
        }
        self.argument_counts = counts;
    }

    fn unique_directives(&mut self, r: Range) {
        let dirs = self.doc.dirs(r);
        let mut seen: Vec<&str> = Vec::new();
        for dir in dirs {
            let Some(def) = self.schema.directive(dir.name) else {
                continue;
            };
            if def.repeatable {
                continue;
            }
            if seen.contains(&dir.name) {
                let msg = format!("Duplicate directive \"{}\"", dir.name);
                self.err("UniqueDirectivesPerLocation", msg, vec![dir.pos]);
                continue;
            }
            seen.push(dir.name);
        }
    }

    fn single_field_subscription(&mut self, i: u32) {
        let Some(sub) = self.schema.ty(self.schema.subscription) else {
            return;
        };
        let op = &self.doc.ops[i as usize];
        let mut names = Names::default();
        let mut visited = Names::default();
        self.collect_fields(op.set, sub, &mut names, &mut visited);
        // the spec's "Single root field": no @skip / @include at the top level, there has to be
        // a field to subscribe to
        visited.clear();
        let subject = || match op.name {
            Some(n) => format!("Subscription \"{n}\""),
            None => "Anonymous Subscription".into(),
        };
        if self.conditional_root(op.set, &mut visited) {
            let msg = format!(
                "{} must not use `@skip` or `@include` directives in the top level selection.",
                subject()
            );
            self.err("SingleFieldSubscriptions", msg, vec![op.pos]);
        }
        if names.keys.len() > 1 {
            let msg = format!("{} must select only one top level field.", subject());
            self.err("SingleFieldSubscriptions", msg, vec![op.pos]);
        }
        for &name in &names.keys {
            if !name.starts_with("__") {
                continue;
            }
            let msg = format!(
                "{} must not select an introspection top level field.",
                subject()
            );
            self.err("SingleFieldSubscriptions", msg, vec![op.pos]);
        }
    }

    /// Does a selection in `r` (through fragments, not into fields) carry @skip or @include?
    fn conditional_root(&self, r: Range, visited: &mut Names<'a, ()>) -> bool {
        let doc = self.doc;
        doc.set(r).iter().any(|&sel| {
            if doc
                .sel_dirs(sel)
                .iter()
                .any(|dir| matches!(dir.name, "skip" | "include"))
            {
                return true;
            }
            match sel {
                Sel::Field(_) => false,
                Sel::Inline(i) => self.conditional_root(doc.inlines[i as usize].set, visited),
                Sel::Spread(i) => {
                    let name = doc.spreads[i as usize].name;
                    if !visited.insert(name, ()) {
                        return false;
                    }
                    self.frags.get(name).is_some_and(|&frag_index| {
                        self.conditional_root(doc.frags[frag_index as usize].set, visited)
                    })
                }
            }
        })
    }

    // graphql-tools' collect_fields, by field name
    fn collect_fields(
        &self,
        r: Range,
        parent: &TypeDef,
        names: &mut Names<'a, ()>,
        visited: &mut Names<'a, ()>,
    ) {
        let doc = self.doc;
        for &sel in doc.set(r) {
            match sel {
                Sel::Field(f) => {
                    names.insert(doc.fields[f as usize].name, ());
                }
                Sel::Inline(inline_index) => {
                    let inline = &doc.inlines[inline_index as usize];
                    if self.condition_matches(inline.cond, parent) {
                        self.collect_fields(inline.set, parent, names, visited);
                    }
                }
                Sel::Spread(spread_index) => {
                    let name = doc.spreads[spread_index as usize].name;
                    if !visited.insert(name, ()) {
                        continue;
                    }
                    let Some(&frag_index) = self.frags.get(name) else {
                        continue;
                    };
                    let fragment = &doc.frags[frag_index as usize];
                    if self.condition_matches(Some(fragment.cond), parent) {
                        self.collect_fields(fragment.set, parent, names, visited);
                    }
                }
            }
        }
    }

    fn condition_matches(&self, cond: Option<&str>, parent: &TypeDef) -> bool {
        let Some(cond) = cond else { return true };
        let Some(ct) = self.schema.type_by_name(cond) else {
            return false;
        };
        if ct.name == parent.name {
            return true;
        }
        match ct.kind {
            Kind::Interface => parent.implements(ct.name),
            Kind::Union => ct.members.contains(&parent.name),
            _ => false,
        }
    }

    fn no_unused_fragments(&mut self) {
        let mut reachable: HashSet<&str> = HashSet::new();
        let mut queue: std::collections::VecDeque<&str> =
            self.frags_in_use.iter().copied().collect();
        while let Some(f) = queue.pop_front() {
            if !reachable.insert(f) {
                continue;
            }
            let Some(spreads) = self.frag_spreads.get(f) else {
                continue;
            };
            for s in spreads {
                if !reachable.contains(s) {
                    queue.push_back(s);
                }
            }
        }
        let doc = self.doc;
        // reported ones join the reachable ones: a name written twice is reported once
        for f in &doc.frags {
            if !reachable.insert(f.name) {
                continue;
            }
            let msg = format!("Fragment \"{}\" is never used.", f.name);
            self.err("NoUnusedFragments", msg, vec![]);
        }
    }

    // NoFragmentsCycle: a DFS from each fragment, through spreads at any depth. Missing a deep
    // one lets a fragment that spreads itself reach the planner, which never ends.
    fn no_fragments_cycle(&mut self, root: u32) {
        enum Frame<'a> {
            EnterFragment(u32),
            ExitFragment(&'a str),
            EnterSpread(u32),
            PopSpread,
        }
        let doc = self.doc;
        let mut path: Vec<u32> = Vec::new();
        let mut index: FxMap<&str, usize> = FxMap::default();
        let mut stack = vec![Frame::EnterFragment(root)];
        while let Some(frame) = stack.pop() {
            match frame {
                Frame::ExitFragment(name) => {
                    index.remove(name);
                }
                Frame::PopSpread => {
                    path.pop();
                }
                Frame::EnterFragment(frag_index) => {
                    let f = &doc.frags[frag_index as usize];
                    if !self.cycle_visited.insert(f.name) {
                        continue;
                    }
                    let spreads = nested_spreads(doc, f.set);
                    if spreads.is_empty() {
                        continue;
                    }
                    index.insert(f.name, path.len());
                    stack.push(Frame::ExitFragment(f.name));
                    for s in spreads.into_iter().rev() {
                        stack.push(Frame::EnterSpread(s));
                    }
                }
                Frame::EnterSpread(spread_index) => {
                    let name = doc.spreads[spread_index as usize].name;
                    match index.get(name) {
                        None => {
                            if let Some(&frag_index) = self.frags.get(name) {
                                path.push(spread_index);
                                stack.push(Frame::PopSpread);
                                stack.push(Frame::EnterFragment(frag_index));
                            }
                        }
                        Some(&at) => {
                            path.push(spread_index);
                            let cycle = &path[at..];
                            let via: Vec<String> = cycle[..cycle.len() - 1]
                                .iter()
                                .map(|&s| format!("\"{}\"", doc.spreads[s as usize].name))
                                .collect();
                            let locs = cycle.iter().map(|&s| doc.spreads[s as usize].pos).collect();
                            let msg = if via.is_empty() {
                                format!("Cannot spread fragment \"{name}\" within itself.")
                            } else {
                                format!(
                                    "Cannot spread fragment \"{name}\" within itself via {}.",
                                    via.join(", ")
                                )
                            };
                            self.err("NoFragmentsCycle", msg, locs);
                            path.pop();
                        }
                    }
                }
            }
        }
    }

    fn reach_vars(&self, from: Scope<'a>, visited: &mut Scopes<'a, ()>, seen: &mut Names<'a, ()>) {
        if !visited.insert(from, ()) {
            return;
        }
        if let Some(used) = self.used.get(from) {
            for &v in used {
                seen.insert(v, ());
            }
        }
        if let Some(spreads) = self.spreads.get(from) {
            for s in spreads {
                self.reach_vars(Scope::Frag(s), visited, seen);
            }
        }
    }

    /// NoUnusedVariables and NoUndefinedVariables, from one walk per operation over what it
    /// reaches. Every unused variable is reported before the first undefined one.
    fn unused_and_undefined_variables(&mut self) {
        let mut unused = Vec::new();
        let mut undefined = Vec::new();
        for (op, defined) in self.defined.iter() {
            let mut used = Names::default();
            self.reach_vars(Scope::Op(op), &mut Scopes::default(), &mut used);
            for v in defined.iter().filter(|v| used.get(*v).is_none()) {
                unused.push(match op {
                    Some(op) => format!("Variable \"${v}\" is never used in operation \"{op}\"."),
                    None => format!("Variable \"${v}\" is never used."),
                });
            }
            let mut defined_names = Names::default();
            for &v in defined {
                defined_names.insert(v, ());
            }
            for v in used
                .keys
                .iter()
                .filter(|&&v| defined_names.get(v).is_none())
            {
                undefined.push(match op {
                    Some(op) => format!("Variable \"${v}\" is not defined by operation \"{op}\"."),
                    None => format!("Variable \"${v}\" is not defined."),
                });
            }
        }
        for msg in unused {
            self.err("NoUnusedVariables", msg, vec![]);
        }
        for msg in undefined {
            self.err("NoUndefinedVariables", msg, vec![]);
        }
    }

    fn variables_in_allowed_position(&mut self) {
        let mut errs = Vec::new();
        let doc = self.doc;
        for (k, defs) in self.var_defs_by_scope.iter() {
            // a name defined twice is checked against its first definition
            let mut by_name = Names::default();
            for &i in defs {
                by_name.insert(doc.vars[i as usize].name, i);
            }
            self.incorrect_usages(k, &by_name, &mut Scopes::default(), &mut errs);
        }
        for (msg, pos) in errs {
            self.err("VariablesInAllowedPosition", msg, vec![pos]);
        }
    }

    fn incorrect_usages(
        &self,
        from: Scope<'a>,
        by_name: &Names<'_, u32>,
        visited: &mut Scopes<'a, ()>,
        errs: &mut Vec<(String, u32)>,
    ) {
        if !visited.insert(from, ()) {
            return;
        }
        let doc = self.doc;
        for usage in self.var_usages.get(from).into_iter().flatten() {
            let VarUsage {
                name,
                expected,
                position_has_default,
                one_of_parent,
            } = *usage;
            let Some(var) = by_name.get(name).map(|&i| &doc.vars[i as usize]) else {
                continue;
            };
            let non_null_default = var.default.as_ref().is_some_and(|v| *v != Value::Null);
            let var_ty = match &var.ty {
                t @ Ty::NonNull(_) => t.clone(),
                t if non_null_default => Ty::NonNull(Box::new(t.clone())),
                t => t.clone(),
            };
            let effective = match (position_has_default, expected) {
                (true, Ty::NonNull(inner)) => &**inner,
                _ => expected,
            };
            if !self.schema.is_subtype(&var_ty, effective) {
                errs.push((
                    format!(
                        "Variable \"${name}\" of type \"{var_ty}\" used in position expecting type \"{expected}\"."
                    ),
                    var.pos,
                ));
            }
            if let Some(one_of) = one_of_parent {
                if !var.ty.is_non_null() {
                    errs.push((
                        format!(
                            "Variable \"${name}\" is of type \"{}\" but must be non-nullable to be used for OneOf Input Object \"{one_of}\".",
                            var.ty
                        ),
                        var.pos,
                    ));
                }
            }
        }
        if let Some(spreads) = self.spreads.get(from) {
            for s in spreads {
                self.incorrect_usages(Scope::Frag(s), by_name, visited, errs);
            }
        }
    }

    // ---- defer rules ----

    fn defer_on_root(&mut self, i: u32) {
        let op = &self.doc.ops[i as usize];
        let (kind, root) = match op.kind {
            OpKind::Mutation => ("mutation", self.schema.mutation),
            OpKind::Subscription => ("subscription", self.schema.subscription),
            _ => return,
        };
        let Some(root) = self.schema.ty(root) else {
            return;
        };
        let mut visited = Vec::new();
        if self.defer_root_walk(op.set, kind, root.name, &mut visited) {
            self.defer_checked.extend(visited);
        }
    }

    fn defer_root_walk(
        &mut self,
        r: Range,
        kind: &str,
        root: &str,
        visited: &mut Vec<&'a str>,
    ) -> bool {
        let doc = self.doc;
        let mut valid = true;
        for &sel in doc.set(r) {
            match sel {
                Sel::Field(_) => {}
                Sel::Spread(spread_index) => {
                    let sp = &doc.spreads[spread_index as usize];
                    if let Some(defer) = doc.dirs(sp.dirs).iter().find(|x| x.name == "defer") {
                        valid = false;
                        self.defer_root_error(defer.pos, kind, root);
                    }
                    if visited.contains(&sp.name) {
                        continue;
                    }
                    visited.push(sp.name);
                    let Some(&frag_index) = self.frags.get(sp.name) else {
                        continue;
                    };
                    if !self.defer_checked.contains(sp.name) {
                        let set = doc.frags[frag_index as usize].set;
                        valid = self.defer_root_walk(set, kind, root, visited) && valid;
                    }
                }
                Sel::Inline(inline_index) => {
                    let fragment = &doc.inlines[inline_index as usize];
                    if let Some(defer) = doc.dirs(fragment.dirs).iter().find(|x| x.name == "defer")
                    {
                        valid = false;
                        self.defer_root_error(defer.pos, kind, root);
                    }
                    valid = self.defer_root_walk(fragment.set, kind, root, visited) && valid;
                }
            }
        }
        valid
    }

    fn defer_root_error(&mut self, pos: u32, kind: &str, root: &str) {
        let msg = format!("Defer directive cannot be used on root {kind} type \"{root}\".");
        self.err("DeferDirectiveOnRootField", msg, vec![pos]);
    }

    fn defer_in_subscription(&mut self, r: Range, at_root: bool) {
        let doc = self.doc;
        for &sel in doc.set(r) {
            for dir in doc.sel_dirs(sel) {
                let never = doc
                    .args(dir.args)
                    .iter()
                    .any(|a| a.name == "if" && a.value == Value::Bool(false));
                if dir.name == "defer" && !at_root && !never {
                    self.err(
                        "DEFER_IN_SUBSCRIPTION",
                        "`@defer` is not supported in subscriptions.".into(),
                        vec![dir.pos],
                    );
                }
            }
            match sel {
                Sel::Field(f) => self.defer_in_subscription(doc.fields[f as usize].set, false),
                Sel::Inline(f) => self.defer_in_subscription(doc.inlines[f as usize].set, at_root),
                Sel::Spread(s) => {
                    let name = doc.spreads[s as usize].name;
                    if !self.defer_walked.insert((name, at_root)) {
                        continue;
                    }
                    if let Some(&frag_index) = self.frags.get(name) {
                        self.defer_in_subscription(doc.frags[frag_index as usize].set, at_root);
                    }
                }
            }
        }
    }

    fn defer_label(&mut self, dir_index: u32) {
        let doc = self.doc;
        let dir = &doc.dirs[dir_index as usize];
        let Some(arg) = doc.args(dir.args).iter().find(|a| a.name == "label") else {
            return;
        };
        match &arg.value {
            Value::Null => {}
            Value::Str(raw) => {
                let label = unquote(raw);
                match self.defer_labels.get(&*label) {
                    Some(&known) => self.err(
                        "DeferDirectiveLabel",
                        "Value for argument \"defer(label:)\" must be unique across all Defer directive usages.".into(),
                        vec![known, dir.pos],
                    ),
                    None => {
                        self.defer_labels.insert(label.into_owned(), dir.pos);
                    }
                }
            }
            _ => self.err(
                "DeferDirectiveLabel",
                "Argument \"@defer(label:)\" must be a static string.".into(),
                vec![dir.pos],
            ),
        }
    }

    // ---- the router's limits ----

    fn node_set(&self, n: Node) -> Option<Range> {
        let doc = self.doc;
        Some(match n {
            Node::Op(i) => doc.ops[i as usize].set,
            Node::Frag(i) => doc.frags[i as usize].set,
            Node::Sel(Sel::Field(i)) => doc.fields[i as usize].set,
            Node::Sel(Sel::Inline(i)) => doc.inlines[i as usize].set,
            Node::Sel(Sel::Spread(_)) => return None,
        })
    }

    fn node_dirs(&self, n: Node) -> usize {
        let doc = self.doc;
        let r = match n {
            Node::Op(i) => doc.ops[i as usize].dirs,
            Node::Frag(i) => doc.frags[i as usize].dirs,
            Node::Sel(s) => return doc.sel_dirs(s).len(),
        };
        r.len()
    }

    fn max_depth(&mut self, cfg: &MaxDepth) {
        let mut visited = FxMap::default();
        let doc = self.doc;
        for &def in &doc.defs {
            let Def::Op(i) = def else { continue };
            if self.count_depth(cfg, &mut visited, Node::Op(i), 0).is_err() {
                self.err(
                    "MAX_DEPTH_EXCEEDED",
                    "Query depth limit exceeded.".into(),
                    vec![],
                );
            }
        }
    }

    fn count_depth(
        &self,
        cfg: &MaxDepth,
        visited: &mut FxMap<&'a str, Visited>,
        node: Node,
        mut parent_depth: usize,
    ) -> Result<usize, ()> {
        let doc = self.doc;
        let check = |n: usize| if n > cfg.n { Err(()) } else { Ok(n) };
        if cfg.ignore_introspection {
            if let Node::Sel(Sel::Field(f)) = node {
                if matches!(doc.fields[f as usize].name, "__schema" | "__type") {
                    return Ok(0);
                }
            }
        }
        let mut depth = check(parent_depth)?;
        if let Some(r) = self.node_set(node) {
            for &child in doc.set(r) {
                let inc = if cfg.flatten_fragments && !matches!(child, Sel::Field(_)) {
                    0
                } else {
                    1
                };
                let c = self.count_depth(cfg, visited, Node::Sel(child), parent_depth + inc)?;
                depth = depth.max(c);
            }
        }
        let Node::Sel(Sel::Spread(spread_index)) = node else {
            return Ok(depth);
        };
        if !cfg.flatten_fragments {
            parent_depth += 1;
        }
        let name = doc.spreads[spread_index as usize].name;
        match visited.get(name) {
            Some(Visited::Counted(n)) => return check(parent_depth + n),
            Some(Visited::Visiting) => return Ok(depth),
            None => {}
        }
        visited.insert(name, Visited::Visiting);
        if let Some(&frag_index) = self.frags.get(name) {
            let fd = self.count_depth(cfg, visited, Node::Frag(frag_index), 0)?;
            visited.insert(name, Visited::Counted(fd));
            depth = depth.max(check(parent_depth + fd)?);
        }
        Ok(depth)
    }

    // MaxDirectivesRule and MaxAliasesRule count the same way
    fn max_count(&mut self, n: usize, code: &'static str, msg: &str, counted: Counted) {
        let mut visited = FxMap::default();
        let doc = self.doc;
        for &def in &doc.defs {
            let Def::Op(i) = def else { continue };
            if self.count(n, counted, &mut visited, Node::Op(i)).is_err() {
                self.err(code, msg.into(), vec![]);
            }
        }
    }

    fn count(
        &self,
        n: usize,
        counted: Counted,
        visited: &mut FxMap<&'a str, Visited>,
        node: Node,
    ) -> Result<usize, ()> {
        let doc = self.doc;
        let check = |c: usize| if c > n { Err(()) } else { Ok(c) };
        let own = match (counted, node) {
            (Counted::Directives, _) => self.node_dirs(node),
            (Counted::Aliases, Node::Sel(Sel::Field(f))) => {
                doc.fields[f as usize].alias.is_some() as usize
            }
            (Counted::Aliases, _) => 0,
        };
        let mut total = check(own)?;
        if let Some(r) = self.node_set(node) {
            for &child in doc.set(r) {
                let c = self.count(n, counted, visited, Node::Sel(child))?;
                total = check(total + c)?;
            }
        }
        let Node::Sel(Sel::Spread(spread_index)) = node else {
            return Ok(total);
        };
        let name = doc.spreads[spread_index as usize].name;
        match visited.get(name) {
            Some(Visited::Counted(c)) => return check(total + c),
            Some(Visited::Visiting) => return Ok(total),
            None => {}
        }
        visited.insert(name, Visited::Visiting);
        if let Some(&frag_index) = self.frags.get(name) {
            let c = self.count(n, counted, visited, Node::Frag(frag_index))?;
            visited.insert(name, Visited::Counted(c));
            total = check(total + c)?;
        }
        Ok(total)
    }

    fn max_defers(&mut self, n: usize) {
        let mut cache = FxMap::default();
        let doc = self.doc;
        for &def in &doc.defs {
            let Def::Op(i) = def else { continue };
            let mut tally = DeferTally::up_to(n);
            self.count_defers(&mut cache, doc.ops[i as usize].set, &mut tally);
            if let Some(at) = tally.first_crossing {
                self.err(
                    "MAX_DEFERS_EXCEEDED",
                    "Defer limit exceeded.".into(),
                    vec![at],
                );
            }
        }
    }

    /// Adds the defers a set plans to `tally`, fragments and fields at any depth
    fn count_defers(&self, cache: &mut FxMap<&'a str, Visited>, r: Range, tally: &mut DeferTally) {
        let doc = self.doc;
        for &sel in doc.set(r) {
            match sel {
                Sel::Field(f) => self.count_defers(cache, doc.fields[f as usize].set, tally),
                Sel::Inline(inline_index) => {
                    let fragment = &doc.inlines[inline_index as usize];
                    match defer_of(doc, fragment.dirs) {
                        Some((pos, true)) => {
                            let inside = self.defers_inside(cache, fragment.set);
                            tally.add(conditional_defer_cost(inside), pos);
                        }
                        defer => {
                            if let Some((pos, _)) = defer {
                                tally.add(1, pos);
                            }
                            self.count_defers(cache, fragment.set, tally);
                        }
                    }
                }
                Sel::Spread(spread_index) => {
                    let sp = &doc.spreads[spread_index as usize];
                    let inside = self.fragment_defers(cache, sp.name);
                    match defer_of(doc, sp.dirs) {
                        Some((pos, true)) => tally.add(conditional_defer_cost(inside), pos),
                        defer => {
                            if let Some((pos, _)) = defer {
                                tally.add(1, pos);
                            }
                            tally.add(inside, sp.pos);
                        }
                    }
                }
            }
        }
    }

    /// How many defers a set plans on its own, without a limit to cross
    fn defers_inside(&self, cache: &mut FxMap<&'a str, Visited>, r: Range) -> usize {
        let mut tally = DeferTally::up_to(usize::MAX);
        self.count_defers(cache, r, &mut tally);
        tally.total
    }

    fn fragment_defers(&self, cache: &mut FxMap<&'a str, Visited>, name: &str) -> usize {
        let Some((&name, &frag_index)) = self.frags.get_key_value(name) else {
            return 0;
        };
        match cache.get(name) {
            Some(Visited::Counted(c)) => return *c,
            Some(Visited::Visiting) => return 0,
            None => {}
        }
        cache.insert(name, Visited::Visiting);
        let c = self.defers_inside(cache, self.doc.frags[frag_index as usize].set);
        cache.insert(name, Visited::Counted(c));
        c
    }
}

/// The defers an operation plans so far, and where the count first went over the limit
struct DeferTally {
    limit: usize,
    total: usize,
    first_crossing: Option<u32>,
}

impl DeferTally {
    fn up_to(limit: usize) -> Self {
        DeferTally {
            limit,
            total: 0,
            first_crossing: None,
        }
    }

    fn add(&mut self, defers: usize, at: u32) {
        self.total = self.total.saturating_add(defers);
        if self.first_crossing.is_none() && self.total > self.limit {
            self.first_crossing = Some(at);
        }
    }
}

/// A `@defer(if: $var)` is planned both ways, deferred and inline, so what's inside it counts
/// twice, plus one for the defer itself.
fn conditional_defer_cost(inside: usize) -> usize {
    inside.saturating_mul(2).saturating_add(1)
}

/// The first `@defer` in a directive list: where it is and whether its `if` is a variable.
fn defer_of(doc: &Doc, r: Range) -> Option<(u32, bool)> {
    let dir = doc.dirs(r).iter().find(|x| x.name == "defer")?;
    let conditional = doc
        .args(dir.args)
        .iter()
        .any(|a| a.name == "if" && matches!(a.value, Value::Var(_)));
    Some((dir.pos, conditional))
}

/// Every spread in a selection set, at any depth, without going into the fragments they spread.
/// The set's own spreads come first in document order, then the nested sets' depth first, the
/// last nested set first. That order decides the order of the NoFragmentsCycle errors.
fn nested_spreads(doc: &Doc, r: Range) -> Vec<u32> {
    let mut out = Vec::new();
    let mut sets = vec![r];
    while let Some(set) = sets.pop() {
        for &sel in doc.set(set) {
            match sel {
                Sel::Spread(s) => out.push(s),
                Sel::Field(f) => sets.push(doc.fields[f as usize].set),
                Sel::Inline(f) => sets.push(doc.inlines[f as usize].set),
            }
        }
    }
    out
}
