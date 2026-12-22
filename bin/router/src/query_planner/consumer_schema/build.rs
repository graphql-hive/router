//! The consumer schema on [`crate::sdl`]: the supergraph without what's `@inaccessible` or
//! federation's own, plus the introspection types and `@defer`. It borrows from the
//! supergraph's text and from the introspection schema's.

use std::sync::LazyLock;

use crate::query_planner::federation_spec::{
    definitions::{
        ContextFieldValueScalar, CorePurposesEnum, JoinContextArgumentInput,
        JoinDirectiveArgumentsScalar, JoinFieldSetScalar, JoinFieldValueScalar, JoinGraphEnum,
        LinkImportScalar, LinkPurposeEnum, PolicyPolicyScalar, RequiresScopesScopeScalar,
    },
    demand_control::{CostDirective, ListSizeDirective},
    directives::{
        AuthenticatedDirective, ContextDirective, CoreDirective, InaccessibleDirective,
        JoinEnumValueDirective, JoinFieldDirective, JoinGraphDirective, JoinImplementsDirective,
        JoinTypeDirective, JoinUnionMemberDirective, LinkDirective, PolicyDirective,
        RequiresScopesDirective, TagDirective,
    },
    join_directive::JoinDirectiveDirective,
    join_owner::JoinOwnerDirective,
};

use crate::sdl::{self, Def, Directive, Document, InputValue, Kind};

pub(crate) static DIRECTIVES_TO_STRIP: [&str; 19] = [
    JoinTypeDirective::NAME,
    JoinEnumValueDirective::NAME,
    JoinFieldDirective::NAME,
    JoinImplementsDirective::NAME,
    JoinUnionMemberDirective::NAME,
    JoinGraphDirective::NAME,
    JoinOwnerDirective::NAME,
    JoinDirectiveDirective::NAME,
    LinkDirective::NAME,
    TagDirective::NAME,
    InaccessibleDirective::NAME,
    CoreDirective::NAME,
    AuthenticatedDirective::NAME,
    RequiresScopesDirective::NAME,
    PolicyDirective::NAME,
    CostDirective::NAME,
    ListSizeDirective::NAME,
    ContextDirective::NAME,
    ContextDirective::FROM_CONTEXT_NAME,
];

pub(crate) static DEFINITIONS_TO_STRIP: [&str; 11] = [
    LinkPurposeEnum::NAME,
    LinkImportScalar::NAME,
    JoinGraphEnum::NAME,
    JoinFieldSetScalar::NAME,
    JoinDirectiveArgumentsScalar::NAME,
    CorePurposesEnum::NAME,
    RequiresScopesScopeScalar::NAME,
    PolicyPolicyScalar::NAME,
    ContextFieldValueScalar::NAME,
    JoinContextArgumentInput::NAME,
    JoinFieldValueScalar::NAME,
];

static INTROSPECTION: LazyLock<Document<'static>> = LazyLock::new(|| {
    sdl::parse(include_str!("introspection_schema.graphql")).expect("valid introspection schema")
});

static DEFER: LazyLock<Document<'static>> = LazyLock::new(|| {
    sdl::parse(
        "directive @defer(if: Boolean! = true, label: String) on FRAGMENT_SPREAD | INLINE_FRAGMENT",
    )
    .expect("valid @defer definition")
});

/// `defer` adds `@defer`, so operations that use it pass validation and introspection shows it
pub fn consumer_document<'a>(supergraph: &Document<'a>, defer: bool) -> Document<'a> {
    let mut defs: Vec<Def<'a>> = supergraph.defs.iter().filter_map(keep).collect();
    let query = query_type(&defs);
    for def in &INTROSPECTION.defs {
        match def {
            Def::Type(t) if t.kind == Kind::Object && t.name == "Query" => {
                match defs.iter_mut().find_map(|d| match d {
                    Def::Type(q) if q.kind == Kind::Object && Some(q.name) == query => Some(q),
                    _ => None,
                }) {
                    Some(q) => q.fields.extend(t.fields.iter().cloned()),
                    None => defs.push(def.clone()),
                }
            }
            // supergraphs may define built-in directives (`@oneOf`), theirs stay
            Def::Directive(d) if has_directive(&defs, d.name) => {}
            _ => defs.push(def.clone()),
        }
    }
    if defer && !has_directive(&defs, "defer") {
        defs.extend(DEFER.defs.iter().cloned());
    }
    // the values' decoded strings, from the supergraph and the introspection schema
    let mut decoded = supergraph.decoded.clone();
    decoded.extend(INTROSPECTION.decoded.iter().cloned());
    decoded.extend(DEFER.decoded.iter().cloned());
    decoded.sort_unstable_by_key(|(at, _)| *at);
    Document { defs, decoded }
}

fn has_directive(defs: &[Def<'_>], name: &str) -> bool {
    defs.iter()
        .any(|d| matches!(d, Def::Directive(existing) if existing.name == name))
}

/// The query type's name: the schema definition's, else a type named `Query`
fn query_type<'a>(defs: &[Def<'a>]) -> Option<&'a str> {
    let named = defs.iter().find_map(|d| match d {
        Def::Schema(s) => s.ops.iter().find(|(op, _)| *op == "query").map(|(_, t)| *t),
        _ => None,
    });
    named.or_else(|| {
        defs.iter().find_map(|d| match d {
            Def::Type(t) if t.kind == Kind::Object && t.name == "Query" => Some(t.name),
            _ => None,
        })
    })
}

fn inaccessible(dirs: &[Directive<'_>]) -> bool {
    dirs.iter().any(|d| d.name == InaccessibleDirective::NAME)
}

fn strip<'a>(dirs: &[Directive<'a>]) -> Vec<Directive<'a>> {
    dirs.iter()
        .filter(|d| !DIRECTIVES_TO_STRIP.contains(&d.name))
        .cloned()
        .collect()
}

fn inputs<'a>(values: &[InputValue<'a>]) -> Vec<InputValue<'a>> {
    values
        .iter()
        .filter(|v| !inaccessible(&v.dirs))
        .map(|v| InputValue {
            dirs: strip(&v.dirs),
            ..v.clone()
        })
        .collect()
}

fn keep<'a>(def: &Def<'a>) -> Option<Def<'a>> {
    match def {
        Def::Schema(s) => Some(Def::Schema(sdl::SchemaDef {
            dirs: strip(&s.dirs),
            ..s.clone()
        })),
        Def::Directive(d) if DIRECTIVES_TO_STRIP.contains(&d.name) => None,
        Def::Directive(d) => Some(Def::Directive(sdl::DirectiveDef {
            args: inputs(&d.args),
            ..d.clone()
        })),
        Def::Type(t) if inaccessible(&t.dirs) || DEFINITIONS_TO_STRIP.contains(&t.name) => None,
        Def::Type(t) => Some(Def::Type(sdl::TypeDef {
            dirs: strip(&t.dirs),
            fields: t
                .fields
                .iter()
                .filter(|f| !inaccessible(&f.dirs))
                .map(|f| sdl::Field {
                    args: inputs(&f.args),
                    dirs: strip(&f.dirs),
                    ..f.clone()
                })
                .collect(),
            values: t
                .values
                .iter()
                .filter(|v| !inaccessible(&v.dirs))
                .map(|v| sdl::EnumValue {
                    dirs: strip(&v.dirs),
                    ..v.clone()
                })
                .collect(),
            inputs: inputs(&t.inputs),
            ..t.clone()
        })),
    }
}
