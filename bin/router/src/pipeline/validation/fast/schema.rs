// Compact validation schema, built once from a graphql-tools schema document. Lookups follow
// graphql-tools: a type or a field by name is the first one defined, the directive map the
// validator keeps is the last one, `directive_by_name` the first.

use super::doc::Ty;
use crate::query_planner::planner::lex::FxMap;
use graphql_tools::static_graphql::schema as gs;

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

    pub fn new(doc: &gs::Document) -> Schema {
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
        for def in &doc.definitions {
            match def {
                gs::Definition::TypeDefinition(t) => {
                    let id = s.types.len() as u32;
                    let t = type_def(t);
                    s.type_ids.entry(t.name.clone()).or_insert(id);
                    s.types.push(t);
                }
                gs::Definition::DirectiveDefinition(d) => {
                    let id = s.dirs.len() as u32;
                    s.dir_first.entry(d.name.as_str().into()).or_insert(id);
                    s.dir_last.insert(d.name.as_str().into(), id);
                    s.dirs.push(DirDef {
                        name: d.name.as_str().into(),
                        args: d.arguments.iter().map(input_value).collect(),
                        repeatable: d.repeatable,
                        locations: d.locations.iter().filter_map(loc).map(Loc::bit).sum(),
                    });
                }
                _ => {}
            }
        }
        let object = |name: Option<&String>| {
            let id = name.map_or(NONE, |n| s.type_id(n));
            match s.ty(id) {
                Some(t) if t.kind == Kind::Object => id,
                _ => NONE,
            }
        };
        let (q, m, sub) = (
            object(doc.query_type_name()),
            object(doc.mutation_type_name()),
            object(doc.subscription_type_name()),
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

fn loc(l: &gs::DirectiveLocation) -> Option<Loc> {
    Some(match l {
        gs::DirectiveLocation::Query => Loc::Query,
        gs::DirectiveLocation::Mutation => Loc::Mutation,
        gs::DirectiveLocation::Subscription => Loc::Subscription,
        gs::DirectiveLocation::Field => Loc::Field,
        gs::DirectiveLocation::FragmentDefinition => Loc::FragmentDefinition,
        gs::DirectiveLocation::FragmentSpread => Loc::FragmentSpread,
        gs::DirectiveLocation::InlineFragment => Loc::InlineFragment,
        _ => return None,
    })
}

pub fn ty(t: &gs::Type) -> Ty {
    match t {
        gs::Type::NamedType(n) => Ty::Named(n.as_str().into()),
        gs::Type::ListType(t) => Ty::List(Box::new(ty(t))),
        gs::Type::NonNullType(t) => Ty::NonNull(Box::new(ty(t))),
    }
}

fn input_value(v: &gs::InputValue) -> InputValue {
    InputValue {
        name: v.name.as_str().into(),
        ty: ty(&v.value_type),
        has_default: v.default_value.is_some(),
    }
}

fn fields(list: &[gs::Field]) -> (Vec<FieldDef>, FxMap<Box<str>, u32>) {
    let mut ids = FxMap::default();
    let defs = list
        .iter()
        .enumerate()
        .map(|(i, f)| {
            ids.entry(f.name.as_str().into()).or_insert(i as u32);
            FieldDef {
                name: f.name.as_str().into(),
                ty: ty(&f.field_type),
                args: f.arguments.iter().map(input_value).collect(),
            }
        })
        .collect();
    (defs, ids)
}

fn names(list: &[String]) -> Vec<Box<str>> {
    list.iter().map(|n| n.as_str().into()).collect()
}

fn type_def(t: &gs::TypeDefinition) -> TypeDef {
    let mut d = TypeDef {
        name: t.name().into(),
        kind: Kind::Scalar,
        fields: Vec::new(),
        field_ids: FxMap::default(),
        interfaces: Vec::new(),
        members: Vec::new(),
        enum_values: Vec::new(),
        input_fields: Vec::new(),
        one_of: t.is_one_of(),
        possible: Vec::new(),
    };
    match t {
        gs::TypeDefinition::Scalar(_) => {}
        gs::TypeDefinition::Object(o) => {
            d.kind = Kind::Object;
            (d.fields, d.field_ids) = fields(&o.fields);
            d.interfaces = names(&o.implements_interfaces);
        }
        gs::TypeDefinition::Interface(i) => {
            d.kind = Kind::Interface;
            (d.fields, d.field_ids) = fields(&i.fields);
            d.interfaces = names(&i.implements_interfaces);
        }
        gs::TypeDefinition::Union(u) => {
            d.kind = Kind::Union;
            d.members = names(&u.types);
        }
        gs::TypeDefinition::Enum(e) => {
            d.kind = Kind::Enum;
            d.enum_values = e.values.iter().map(|v| v.name.as_str().into()).collect();
        }
        gs::TypeDefinition::InputObject(i) => {
            d.kind = Kind::InputObject;
            d.input_fields = i.fields.iter().map(input_value).collect();
        }
    }
    d
}
