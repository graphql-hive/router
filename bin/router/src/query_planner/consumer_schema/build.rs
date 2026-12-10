//! The consumer schema on [`crate::sdl`]: the supergraph without what's `@inaccessible` or
//! federation's own, plus the introspection types and `@defer`. It borrows from the
//! supergraph's text and from the introspection schema's.

use std::sync::LazyLock;

use super::strip_schema_internals::{DEFINITIONS_TO_STRIP, DIRECTIVES_TO_STRIP};
use crate::query_planner::federation_spec::directives::InaccessibleDirective;
use crate::sdl::{self, Def, Dir, Document, InputValue, Kind};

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
    Document { defs }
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

fn inaccessible(dirs: &[Dir<'_>]) -> bool {
    dirs.iter().any(|d| d.name == InaccessibleDirective::NAME)
}

fn strip<'a>(dirs: &[Dir<'a>]) -> Vec<Dir<'a>> {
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

#[cfg(test)]
mod tests {
    use crate::query_planner::utils::parsing::parse_schema;

    /// Prints like the graphql-tools consumer schema over every supergraph fixture
    #[test]
    fn same_as_the_graphql_tools_one() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/fixture");
        let mut files = Vec::new();
        collect(std::path::Path::new(root), &mut files);
        let mut checked = 0;
        for path in files {
            let text = std::fs::read_to_string(&path).unwrap();
            if !text.contains("join__Graph") {
                continue;
            }
            for defer in [false, true] {
                let old = super::super::ConsumerSchema::new_from_supergraph(
                    &parse_schema(&text),
                    &text,
                    defer,
                );
                let new = super::consumer_document(&crate::sdl::parse(&text).unwrap(), defer);
                let printed = new.to_string();
                let new = graphql_tools::parser::parse_schema::<String>(&printed).unwrap();
                assert_eq!(
                    new.to_string(),
                    old.document.to_string(),
                    "{}",
                    path.display()
                );
            }
            checked += 1;
        }
        assert!(checked > 100, "only {checked} supergraphs");
    }

    fn collect(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                collect(&p, out);
            } else if p.extension().is_some_and(|x| x == "graphql")
                && e.metadata().is_ok_and(|m| m.len() < 1_000_000)
            {
                out.push(p);
            }
        }
    }
}
