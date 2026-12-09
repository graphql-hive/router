// Turns a fast doc into the graphql-tools document, for the parts of the router that read one
// (the Hive operation hash, normalization), so graphql-tools doesn't parse the text again.

use super::doc::{Def, Doc, OpKind, Range, Sel, Ty, Value};
use graphql_tools::parser::query as q;
use graphql_tools::parser::Pos;

type S = String;

struct Cv<'d, 'a> {
    d: &'d Doc<'a>,
    // line and column of each node, by its index in the doc
    field_pos: Vec<Pos>,
    inline_pos: Vec<Pos>,
    spread_pos: Vec<Pos>,
    dir_pos: Vec<Pos>,
    var_pos: Vec<Pos>,
    op_pos: Vec<Pos>,
    frag_pos: Vec<Pos>,
}

/// The graphql-tools document graphql-tools would parse from the same text. Selection set spans
/// stay empty: the fast doc doesn't keep brace positions, and nothing reads them.
pub fn to_graphql_tools(d: &Doc) -> q::Document<'static, S> {
    // one position pass for every node
    let mut offs = Vec::with_capacity(
        d.ops.len()
            + d.frags.len()
            + d.fields.len()
            + d.inlines.len()
            + d.spreads.len()
            + d.dirs.len()
            + d.vars.len(),
    );
    let lens = [
        d.ops.len(),
        d.frags.len(),
        d.fields.len(),
        d.inlines.len(),
        d.spreads.len(),
        d.dirs.len(),
        d.vars.len(),
    ];
    offs.extend(d.ops.iter().map(|x| x.pos));
    offs.extend(d.frags.iter().map(|x| x.pos));
    offs.extend(d.fields.iter().map(|x| x.pos));
    offs.extend(d.inlines.iter().map(|x| x.pos));
    offs.extend(d.spreads.iter().map(|x| x.pos));
    offs.extend(d.dirs.iter().map(|x| x.pos));
    offs.extend(d.vars.iter().map(|x| x.pos));
    let all: Vec<Pos> = super::fmt::positions(d.src, &offs)
        .into_iter()
        .map(|(line, column)| Pos { line, column })
        .collect();
    let mut it = all.into_iter();
    let mut take = |n: usize| it.by_ref().take(n).collect::<Vec<_>>();
    let cv = Cv {
        d,
        op_pos: take(lens[0]),
        frag_pos: take(lens[1]),
        field_pos: take(lens[2]),
        inline_pos: take(lens[3]),
        spread_pos: take(lens[4]),
        dir_pos: take(lens[5]),
        var_pos: take(lens[6]),
    };
    cv.doc()
}

impl Cv<'_, '_> {
    fn doc(&self) -> q::Document<'static, S> {
        let definitions = self
            .d
            .defs
            .iter()
            .map(|def| match *def {
                Def::Op(i) => q::Definition::Operation(self.op(i)),
                Def::Frag(i) => {
                    let f = &self.d.frags[i as usize];
                    q::Definition::Fragment(q::FragmentDefinition {
                        position: self.frag_pos[i as usize],
                        name: f.name.to_string(),
                        type_condition: q::TypeCondition::On(f.cond.to_string()),
                        directives: self.dirs(f.dirs),
                        selection_set: self.set(f.set),
                    })
                }
            })
            .collect();
        q::Document { definitions }
    }

    fn op(&self, i: u32) -> q::OperationDefinition<'static, S> {
        let o = &self.d.ops[i as usize];
        let position = self.op_pos[i as usize];
        let name = o.name.map(str::to_string);
        let variable_definitions =
            self.d
                .vars(o.vars)
                .iter()
                .enumerate()
                .map(|(k, v)| q::VariableDefinition {
                    position: self.var_pos[o.vars.0 as usize + k],
                    name: v.name.to_string(),
                    var_type: ty(&v.ty),
                    default_value: v.default.as_ref().map(value),
                });
        let variable_definitions = variable_definitions.collect();
        let directives = self.dirs(o.dirs);
        let selection_set = self.set(o.set);
        match o.kind {
            OpKind::Shorthand => q::OperationDefinition::SelectionSet(selection_set),
            OpKind::Query => q::OperationDefinition::Query(q::Query {
                position,
                name,
                variable_definitions,
                directives,
                selection_set,
            }),
            OpKind::Mutation => q::OperationDefinition::Mutation(q::Mutation {
                position,
                name,
                variable_definitions,
                directives,
                selection_set,
            }),
            OpKind::Subscription => q::OperationDefinition::Subscription(q::Subscription {
                position,
                name,
                variable_definitions,
                directives,
                selection_set,
            }),
        }
    }

    fn set(&self, r: Range) -> q::SelectionSet<'static, S> {
        let items = self
            .d
            .set(r)
            .iter()
            .map(|s| match *s {
                Sel::Field(i) => {
                    let f = &self.d.fields[i as usize];
                    q::Selection::Field(q::Field {
                        position: self.field_pos[i as usize],
                        alias: f.alias.map(str::to_string),
                        name: f.name.to_string(),
                        arguments: self.args(f.args),
                        directives: self.dirs(f.dirs),
                        selection_set: self.set(f.set),
                    })
                }
                Sel::Inline(i) => {
                    let f = &self.d.inlines[i as usize];
                    q::Selection::InlineFragment(q::InlineFragment {
                        position: self.inline_pos[i as usize],
                        type_condition: f.cond.map(|c| q::TypeCondition::On(c.to_string())),
                        directives: self.dirs(f.dirs),
                        selection_set: self.set(f.set),
                    })
                }
                Sel::Spread(i) => {
                    let f = &self.d.spreads[i as usize];
                    q::Selection::FragmentSpread(q::FragmentSpread {
                        position: self.spread_pos[i as usize],
                        fragment_name: f.name.to_string(),
                        directives: self.dirs(f.dirs),
                    })
                }
            })
            .collect();
        q::SelectionSet {
            span: (Pos::default(), Pos::default()),
            items,
        }
    }

    fn dirs(&self, r: Range) -> Vec<q::Directive<'static, S>> {
        self.d
            .dirs(r)
            .iter()
            .enumerate()
            .map(|(k, x)| q::Directive {
                position: self.dir_pos[r.0 as usize + k],
                name: x.name.to_string(),
                arguments: self.args(x.args),
            })
            .collect()
    }

    fn args(&self, r: Range) -> Vec<(S, q::Value<'static, S>)> {
        self.d
            .args(r)
            .iter()
            .map(|a| (a.name.to_string(), value(&a.value)))
            .collect()
    }
}

fn ty(t: &Ty) -> q::Type<'static, S> {
    match t {
        Ty::Named(n) => q::Type::NamedType(n.to_string()),
        Ty::List(t) => q::Type::ListType(Box::new(ty(t))),
        Ty::NonNull(t) => q::Type::NonNullType(Box::new(ty(t))),
    }
}

pub fn value(v: &Value) -> q::Value<'static, S> {
    match v {
        Value::Var(n) => q::Value::Variable(n.to_string()),
        Value::Int(i) => q::Value::Int((*i).into()),
        Value::Float(f) => q::Value::Float(*f),
        Value::Str(raw) => q::Value::String(super::fmt::unquote(raw).into_owned()),
        Value::Bool(b) => q::Value::Boolean(*b),
        Value::Null => q::Value::Null,
        Value::Enum(e) => q::Value::Enum(e.to_string()),
        Value::List(l) => q::Value::List(l.iter().map(value).collect()),
        Value::Object(o) => {
            q::Value::Object(o.iter().map(|(k, v)| (k.to_string(), value(v))).collect())
        }
    }
}
