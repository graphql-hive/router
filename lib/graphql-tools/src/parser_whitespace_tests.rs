use crate::doc::{self, Sel, Value};
use crate::lex::{Lex, Tk};
use crate::sdl::{self, Def, Kind};

/// Keep the token stream fixed and insert ignored GraphQL trivia at every token boundary.
/// This covers whitespace/comments around punctuation too, not just between names.
fn trivia_variants(src: &str) -> Vec<String> {
    let mut lx = Lex::new(src);
    let mut starts = Vec::new();
    while lx.tk != Tk::Eof {
        starts.push(lx.start);
        lx.bump();
    }

    let trivia = [
        " ",
        "\t",
        "\n",
        "\r",
        "\r\n",
        ",",
        "\u{feff}",
        "# boundary comment\n",
        "# boundary comment\r",
    ];
    let mut variants = Vec::with_capacity(starts.len() * trivia.len() + 7);
    for prefix in [" ", "\t", "\n", "\r\n", "\u{feff}", "# leading comment\n"] {
        variants.push(format!("{prefix}{src}"));
    }
    for at in starts.into_iter().skip(1) {
        for gap in trivia {
            let mut variant = src.to_owned();
            variant.insert_str(at, gap);
            variants.push(variant);
        }
    }
    for suffix in [" ", "\t", "\n", "\r\n", ",", "# trailing comment"] {
        variants.push(format!("{src}{suffix}"));
    }

    // Also combine comments and whitespace at every boundary in one stress input.
    let mut stress = src.to_owned();
    let mut lx = Lex::new(src);
    let mut starts = Vec::new();
    while lx.tk != Tk::Eof {
        starts.push(lx.start);
        lx.bump();
    }
    for at in starts.into_iter().skip(1).rev() {
        stress.insert_str(at, " \t# boundary comment\r\n,");
    }
    variants.push(stress);
    variants
}

const SDL: &str = r#"
schema @tag(name: "schema") { query: Root }
scalar Date @tag(name: "scalar")
interface Node @tag(name: "interface") {
  id: ID! @tag(name: "field")
}
type Root implements Node @tag(name: "object") {
  id: ID!
  search(input: Filter = { active: true }) : [Search!]! @tag(name: "field")
}
type User { id: ID! }
union Search = Root | User
enum Role @tag(name: "enum") { ADMIN @tag(name: "enum value") }
input Filter @tag(name: "input") { active: Boolean = true @tag(name: "input field") }
directive @tag(name: String!, nums: [Int!] = [1, 2]) repeatable
  on SCHEMA | SCALAR | OBJECT | FIELD_DEFINITION | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION
"#;

#[test]
fn sdl_keeps_every_definition_member_and_directive_under_ignored_trivia() {
    let baseline = sdl::parse(SDL).expect("reference SDL should parse");
    assert_eq!(baseline.defs.len(), 9);

    let Def::Schema(schema) = &baseline.defs[0] else {
        panic!("schema definition missing");
    };
    assert_eq!(schema.ops, [("query", "Root")]);
    assert_eq!(schema.dirs[0].name, "tag");
    assert_eq!(schema.dirs[0].arg("name"), Some(&Value::Str("\"schema\"")));

    let types: Vec<_> = baseline.types().collect();
    assert_eq!(types.len(), 7);
    assert_eq!(types[0].kind, Kind::Scalar);
    assert_eq!(types[0].name, "Date");
    assert_eq!(
        types[0].dirs[0].arg("name"),
        Some(&Value::Str("\"scalar\""))
    );
    assert_eq!(types[1].kind, Kind::Interface);
    assert_eq!(types[1].name, "Node");
    assert_eq!(
        types[1].dirs[0].arg("name"),
        Some(&Value::Str("\"interface\""))
    );
    assert_eq!(types[1].fields[0].name, "id");
    assert_eq!(types[1].fields[0].ty.to_string(), "ID!");
    assert_eq!(types[1].fields[0].dirs[0].name, "tag");
    assert_eq!(types[2].interfaces, ["Node"]);
    assert_eq!(
        types[2].dirs[0].arg("name"),
        Some(&Value::Str("\"object\""))
    );
    assert_eq!(types[2].fields.len(), 2);
    assert_eq!(types[2].fields[0].name, "id");
    assert_eq!(types[2].fields[1].name, "search");
    assert_eq!(types[2].fields[1].ty.to_string(), "[Search!]!");
    assert_eq!(types[2].fields[1].args.len(), 1);
    assert_eq!(types[2].fields[1].args[0].name, "input");
    assert_eq!(types[2].fields[1].args[0].ty.to_string(), "Filter");
    assert_eq!(
        types[2].fields[1].args[0].default,
        Some(Value::Object(vec![("active", Value::Bool(true))]))
    );
    assert_eq!(types[2].fields[1].dirs[0].name, "tag");
    assert_eq!(types[3].kind, Kind::Object);
    assert_eq!(types[3].name, "User");
    assert_eq!(types[4].kind, Kind::Union);
    assert_eq!(types[4].name, "Search");
    assert_eq!(types[4].members, ["Root", "User"]);
    assert_eq!(types[5].kind, Kind::Enum);
    assert_eq!(types[5].name, "Role");
    assert_eq!(types[5].dirs[0].arg("name"), Some(&Value::Str("\"enum\"")));
    assert_eq!(types[5].values[0].name, "ADMIN");
    assert_eq!(types[5].values[0].dirs[0].name, "tag");
    assert_eq!(types[6].kind, Kind::InputObject);
    assert_eq!(types[6].name, "Filter");
    assert_eq!(types[6].dirs[0].arg("name"), Some(&Value::Str("\"input\"")));
    assert_eq!(types[6].inputs[0].name, "active");
    assert_eq!(types[6].inputs[0].ty.to_string(), "Boolean");
    assert_eq!(types[6].inputs[0].default, Some(Value::Bool(true)));
    assert_eq!(types[6].inputs[0].dirs[0].name, "tag");

    let Def::Directive(definition) = baseline.defs.last().unwrap() else {
        panic!("directive definition missing");
    };
    assert_eq!(definition.name, "tag");
    assert!(definition.repeatable);
    assert_eq!(definition.args.len(), 2);
    assert_eq!(definition.args[0].name, "name");
    assert_eq!(definition.args[0].ty.to_string(), "String!");
    assert_eq!(definition.args[1].name, "nums");
    assert_eq!(definition.args[1].ty.to_string(), "[Int!]");
    assert_eq!(
        definition.args[1].default,
        Some(Value::List(vec![Value::Int(1), Value::Int(2)]))
    );
    assert_eq!(
        definition.locations,
        [
            "SCHEMA",
            "SCALAR",
            "OBJECT",
            "FIELD_DEFINITION",
            "ENUM",
            "ENUM_VALUE",
            "INPUT_OBJECT",
            "INPUT_FIELD_DEFINITION"
        ]
    );

    for variant in trivia_variants(SDL) {
        let parsed = sdl::parse(&variant).expect("ignored trivia must not change SDL parsing");
        assert_eq!(parsed, baseline, "different SDL AST for:\n{variant}");
    }
}

const OPERATION: &str = r#"
query Q($c0: Boolean!) {
  field @include( if: # graphql-js accepts ignored comment/trivia in arguments
    $c0)
  ... @skip ( if : $c0 ) { nested @include(if: $c0) }
}
"#;

#[test]
fn operation_directives_are_nodes_with_their_condition_arguments() {
    let baseline = doc::parse(OPERATION).expect("reference operation should parse");
    assert_eq!(baseline.ops.len(), 1);
    assert_eq!(baseline.vars.len(), 1);
    assert_eq!(baseline.vars[0].name, "c0");

    let operation = &baseline.ops[0];
    let selections = baseline.set(operation.set);
    assert_eq!(selections.len(), 2);
    let Sel::Field(field_id) = selections[0] else {
        panic!("expected field selection");
    };
    let field = &baseline.fields[field_id as usize];
    let directives = baseline.dirs(field.dirs);
    assert_eq!(directives.len(), 1);
    assert_eq!(directives[0].name, "include");
    assert_eq!(baseline.args(directives[0].args)[0].name, "if");
    assert_eq!(baseline.args(directives[0].args)[0].value, Value::Var("c0"));

    let Sel::Inline(inline_id) = selections[1] else {
        panic!("expected inline fragment selection");
    };
    let inline = &baseline.inlines[inline_id as usize];
    let directives = baseline.dirs(inline.dirs);
    assert_eq!(directives.len(), 1);
    assert_eq!(directives[0].name, "skip");
    assert_eq!(baseline.args(directives[0].args)[0].value, Value::Var("c0"));
    let inline_set = baseline.set(inline.set);
    let Sel::Field(nested_id) = inline_set[0] else {
        panic!("expected nested field selection");
    };
    let nested_directives = baseline.dirs(baseline.fields[nested_id as usize].dirs);
    assert_eq!(nested_directives.len(), 1);
    assert_eq!(nested_directives[0].name, "include");
    assert_eq!(
        baseline.args(nested_directives[0].args)[0].value,
        Value::Var("c0")
    );

    for variant in trivia_variants(OPERATION) {
        let parsed = doc::parse(&variant).expect("ignored trivia must not break operation parsing");
        assert_eq!(parsed.ops.len(), 1, "operation missing for:\n{variant}");
        assert_eq!(parsed.vars.len(), 1, "variable missing for:\n{variant}");
        assert_eq!(parsed.dirs.len(), 3, "directive omitted for:\n{variant}");
        assert!(
            parsed.dirs.iter().any(|dir| dir.name == "skip"),
            "@skip omitted from AST for:\n{variant}"
        );
        assert!(
            parsed.dirs.iter().any(|dir| dir.name == "include"),
            "@include omitted from AST for:\n{variant}"
        );
        assert_eq!(
            parsed.args.len(),
            3,
            "directive args omitted for:\n{variant}"
        );
        assert!(parsed.args.iter().all(|arg| arg.name == "if"));
        assert!(parsed.args.iter().all(|arg| arg.value == Value::Var("c0")));
    }
}

#[test]
fn records_current_graphql_js_parser_parity_reproductions() {
    // graphql-js 17.1.0 accepts these (see audits/graphql-parser-parity.md and
    // its upstream parser-test.ts); the current fast parser rejects them.
    for source in [
        "{ node { } }",
        r#"query ("desc" $foo: Int = 42 @dir) { field(foo: $foo) }"#,
        r#""Operation description" query myQuery($a: Int) { field(a: $a) }"#,
    ] {
        assert!(
            doc::parse(source).is_err(),
            "expected the current parser behavior to reproduce for: {source}"
        );
    }
}
