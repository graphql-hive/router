// Compact validation schema, built once from the consumer schema's document. Lookups follow
// graphql-tools: a type or a field by name is the first one defined, the directive map the
// validator keeps is the last one, `directive_by_name` the first. Type extensions don't count,
// as in graphql-tools.

use super::doc::Ty;
use crate::query_planner::planner::lex::FxMap;
use crate::sdl;

pub const NONE: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Scalar,
    Object,
    Interface,
    Union,
    Enum,
    InputObject,
}

pub struct InputValue {
    pub name: Box<str>,
    pub ty: Ty,
    pub has_default: bool,
}

impl InputValue {
    pub fn is_required(&self) -> bool {
        self.ty.is_non_null() && !self.has_default
    }
}

pub struct FieldDef {
    pub name: Box<str>,
    pub ty: Ty,
    pub args: Vec<InputValue>,
}

pub struct TypeDef {
    pub name: Box<str>,
    pub kind: Kind,
    /// object and interface fields
    pub fields: Vec<FieldDef>,
    field_ids: FxMap<Box<str>, u32>,
    /// interfaces an object or interface says it implements
    pub interfaces: Vec<Box<str>>,
    /// union members, as written
    pub members: Vec<Box<str>>,
    pub enum_values: Vec<Box<str>>,
    pub input_fields: Vec<InputValue>,
    pub one_of: bool,
    /// interface: every type implementing it, union: its members the schema defines
    pub possible: Vec<u32>,
}

impl TypeDef {
    pub fn field(&self, name: &str) -> Option<&FieldDef> {
        self.field_ids.get(name).map(|&i| &self.fields[i as usize])
    }
    pub fn input_field(&self, name: &str) -> Option<&InputValue> {
        if self.kind != Kind::InputObject {
            return None;
        }
        self.input_fields.iter().find(|f| &*f.name == name)
    }
    pub fn is_leaf(&self) -> bool {
        matches!(self.kind, Kind::Scalar | Kind::Enum)
    }
    pub fn is_input(&self) -> bool {
        matches!(self.kind, Kind::Scalar | Kind::Enum | Kind::InputObject)
    }
    pub fn is_composite(&self) -> bool {
        matches!(self.kind, Kind::Object | Kind::Interface | Kind::Union)
    }
    pub fn is_abstract(&self) -> bool {
        matches!(self.kind, Kind::Interface | Kind::Union)
    }
    pub fn implements(&self, interface: &str) -> bool {
        self.interfaces.iter().any(|i| &**i == interface)
    }
}

pub struct DirDef {
    pub name: Box<str>,
    pub args: Vec<InputValue>,
    pub repeatable: bool,
    /// bit per `Loc`
    pub locations: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Loc {
    Query,
    Mutation,
    Subscription,
    Field,
    FragmentDefinition,
    FragmentSpread,
    InlineFragment,
}

impl Loc {
    pub fn as_str(self) -> &'static str {
        match self {
            Loc::Query => "QUERY",
            Loc::Mutation => "MUTATION",
            Loc::Subscription => "SUBSCRIPTION",
            Loc::Field => "FIELD",
            Loc::FragmentDefinition => "FRAGMENT_DEFINITION",
            Loc::FragmentSpread => "FRAGMENT_SPREAD",
            Loc::InlineFragment => "INLINE_FRAGMENT",
        }
    }
    pub fn bit(self) -> u32 {
        1 << self as u32
    }
}

pub struct Schema {
    pub types: Vec<TypeDef>,
    type_ids: FxMap<Box<str>, u32>,
    pub query: u32,
    pub mutation: u32,
    pub subscription: u32,
    pub dirs: Vec<DirDef>,
    dir_first: FxMap<Box<str>, u32>,
    dir_last: FxMap<Box<str>, u32>,
}

impl Schema {
    pub fn type_id(&self, name: &str) -> u32 {
        self.type_ids.get(name).copied().unwrap_or(NONE)
    }
    pub fn ty(&self, id: u32) -> Option<&TypeDef> {
        self.types.get(id as usize)
    }
    pub fn type_by_name(&self, name: &str) -> Option<&TypeDef> {
        self.ty(self.type_id(name))
    }
    /// the first `directive` with that name
    pub fn directive_by_name(&self, name: &str) -> Option<&DirDef> {
        self.dir_first.get(name).map(|&i| &self.dirs[i as usize])
    }
    /// the last one, what graphql-tools' context map holds
    pub fn directive(&self, name: &str) -> Option<&DirDef> {
        self.dir_last.get(name).map(|&i| &self.dirs[i as usize])
    }

    pub fn new(doc: &sdl::Document) -> Schema {
        let mut s = Schema {
            types: Vec::new(),
            type_ids: FxMap::default(),
            query: NONE,
            mutation: NONE,
            subscription: NONE,
            dirs: Vec::new(),
            dir_first: FxMap::default(),
            dir_last: FxMap::default(),
        };
        for def in &doc.defs {
            match def {
                sdl::Def::Type(t) if !t.extend => {
                    let id = s.types.len() as u32;
                    let t = type_def(t);
                    s.type_ids.entry(t.name.clone()).or_insert(id);
                    s.types.push(t);
                }
                sdl::Def::Directive(d) => {
                    let id = s.dirs.len() as u32;
                    s.dir_first.entry(d.name.into()).or_insert(id);
                    s.dir_last.insert(d.name.into(), id);
                    s.dirs.push(DirDef {
                        name: d.name.into(),
                        args: d.args.iter().map(input_value).collect(),
                        repeatable: d.repeatable,
                        locations: d
                            .locations
                            .iter()
                            .filter_map(|l| loc(l))
                            .map(Loc::bit)
                            .sum(),
                    });
                }
                _ => {}
            }
        }
        let object = |name: Option<&str>| {
            let id = name.map_or(NONE, |n| s.type_id(n));
            match s.ty(id) {
                Some(t) if t.kind == Kind::Object => id,
                _ => NONE,
            }
        };
        let (q, m, sub) = (
            object(root_type(doc, "query", "Query")),
            object(root_type(doc, "mutation", "Mutation")),
            object(root_type(doc, "subscription", "Subscription")),
        );
        s.query = q;
        s.mutation = m;
        s.subscription = sub;
        for id in 0..s.types.len() {
            let possible = match s.types[id].kind {
                Kind::Interface => {
                    let name = &s.types[id].name;
                    // every distinct type name, the way graphql-tools' type map has them
                    (0..s.types.len() as u32)
                        .filter(|&o| {
                            let t = &s.types[o as usize];
                            s.type_ids.get(&t.name) == Some(&o) && t.implements(name)
                        })
                        .collect()
                }
                Kind::Union => s.types[id]
                    .members
                    .iter()
                    .map(|m| s.type_id(m))
                    .filter(|&m| m != NONE)
                    .collect(),
                _ => continue,
            };
            s.types[id].possible = possible;
        }
        s
    }

    /// graphql-tools' `is_subtype`
    pub fn is_subtype(&self, sub: &Ty, sup: &Ty) -> bool {
        if sub == sup {
            return true;
        }
        if sup.is_non_null() {
            return sub.is_non_null() && self.is_subtype(sub.of(), sup.of());
        }
        if sub.is_non_null() {
            return self.is_subtype(sub.of(), sup);
        }
        if sup.is_list() {
            return sub.is_list() && self.is_subtype(sub.of(), sup.of());
        }
        if sub.is_list() {
            return false;
        }
        let (Some(sub), Some(sup)) = (
            self.type_by_name(sub.inner()),
            self.type_by_name(sup.inner()),
        ) else {
            return false;
        };
        sup.is_abstract()
            && matches!(sub.kind, Kind::Interface | Kind::Object)
            && has_sub_type(sup, sub)
    }

    /// graphql-tools' `do_types_overlap`
    pub fn overlap(&self, t1: &TypeDef, t2: &TypeDef) -> bool {
        if t1.name == t2.name {
            return true;
        }
        if t1.is_abstract() {
            if t2.is_abstract() {
                return t1
                    .possible
                    .iter()
                    .any(|&p| has_sub_type(t2, &self.types[p as usize]));
            }
            return has_sub_type(t1, t2);
        }
        if t2.is_abstract() {
            return has_sub_type(t2, t1);
        }
        false
    }
}

/// an interface or union `abs` has `other` among its types
pub fn has_sub_type(abs: &TypeDef, other: &TypeDef) -> bool {
    match abs.kind {
        Kind::Interface => other.implements(&abs.name),
        Kind::Union => abs.members.contains(&other.name),
        _ => false,
    }
}

/// graphql-tools' root type lookup: the first schema definition naming one, else the first
/// object type called `fallback`
fn root_type<'a>(doc: &sdl::Document<'a>, op: &str, fallback: &str) -> Option<&'a str> {
    let named = doc.defs.iter().find_map(|d| match d {
        sdl::Def::Schema(s) if !s.extend => s.ops.iter().find(|(o, _)| *o == op).map(|(_, t)| *t),
        _ => None,
    });
    named.or_else(|| {
        doc.types()
            .find(|t| !t.extend && t.kind == sdl::Kind::Object && t.name == fallback)
            .map(|t| t.name)
    })
}

fn loc(l: &str) -> Option<Loc> {
    Some(match l {
        "QUERY" => Loc::Query,
        "MUTATION" => Loc::Mutation,
        "SUBSCRIPTION" => Loc::Subscription,
        "FIELD" => Loc::Field,
        "FRAGMENT_DEFINITION" => Loc::FragmentDefinition,
        "FRAGMENT_SPREAD" => Loc::FragmentSpread,
        "INLINE_FRAGMENT" => Loc::InlineFragment,
        _ => return None,
    })
}

fn input_value(v: &sdl::InputValue) -> InputValue {
    InputValue {
        name: v.name.into(),
        ty: v.ty.clone(),
        has_default: v.default.is_some(),
    }
}

fn fields(list: &[sdl::Field]) -> (Vec<FieldDef>, FxMap<Box<str>, u32>) {
    let mut ids = FxMap::default();
    let defs = list
        .iter()
        .enumerate()
        .map(|(i, f)| {
            ids.entry(f.name.into()).or_insert(i as u32);
            FieldDef {
                name: f.name.into(),
                ty: f.ty.clone(),
                args: f.args.iter().map(input_value).collect(),
            }
        })
        .collect();
    (defs, ids)
}

fn names(list: &[&str]) -> Vec<Box<str>> {
    list.iter().map(|&n| n.into()).collect()
}

fn type_def(t: &sdl::TypeDef) -> TypeDef {
    let mut d = TypeDef {
        name: t.name.into(),
        kind: Kind::Scalar,
        fields: Vec::new(),
        field_ids: FxMap::default(),
        interfaces: Vec::new(),
        members: Vec::new(),
        enum_values: Vec::new(),
        input_fields: Vec::new(),
        one_of: t.kind == sdl::Kind::InputObject && t.dirs.iter().any(|d| d.name == "oneOf"),
        possible: Vec::new(),
    };
    match t.kind {
        sdl::Kind::Scalar => {}
        sdl::Kind::Object | sdl::Kind::Interface => {
            d.kind = if t.kind == sdl::Kind::Object {
                Kind::Object
            } else {
                Kind::Interface
            };
            (d.fields, d.field_ids) = fields(&t.fields);
            d.interfaces = names(&t.interfaces);
        }
        sdl::Kind::Union => {
            d.kind = Kind::Union;
            d.members = names(&t.members);
        }
        sdl::Kind::Enum => {
            d.kind = Kind::Enum;
            d.enum_values = t.values.iter().map(|v| v.name.into()).collect();
        }
        sdl::Kind::InputObject => {
            d.kind = Kind::InputObject;
            d.input_fields = t.inputs.iter().map(input_value).collect();
        }
    }
    d
}
