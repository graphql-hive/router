use super::*;
use ConnectVersion::*;

#[test]
fn versioned_grammar() {
    for (version, text, valid) in [
        (V0_1, "id name", true),
        (V0_2, "$.items { id label: 'product-name' }", true),
        (V0_2, "$(false)", true),
        (V0_2, "name?", false),
        (V0_2, "$(name ?? 'unknown')", false),
        (V0_2, "{ id name }", false),
        (V0_3, "out: $.name? # upstream can return null", true),
        (V0_3, "out: $(name ?? 'unknown' ?? 'missing')", true),
        (V0_3, "out: $(name ?? 'unknown' ?! 'missing')", false),
        (V0_3, "...$.inner", false),
        (V0_3, "id, name", false),
        (V0_4, "{ id, label: 'seedling', }", true),
        (V0_4, "{ id, label: 'seedling' height }", false),
        (V0_4, "...{ id: 123 label: 'seedling' }", true),
        (V0_4, "[1 2 3]", true),
        (V0_4, "[1, 2 3]", false),
        (V0_4, "{\"seedling\": 0.000001}", true),
        (
            V0_4,
            "name: $.type->match(['a', {name: 'A'}], [@, null])",
            true,
        ),
        (V0_4, "$args.ids[0]", false),
        (V0_4, "$.a | $.b", false),
        (V0_4, "$.a --- 1", false),
        (V0_4, "$.a > b", false),
        (V0_4, "$.a->default(1)", false),
        (V0_4, "$.a->match('a': 1)", false),
        (V0_4, "names: $.id $.label", false),
    ] {
        let result = Selection::parse(text, version);
        assert_eq!(result.is_ok(), valid, "{version:?} {text:?}: {result:?}");
    }
}

#[test]
fn literal_and_key_contexts() {
    assert!(matches!(
        Selection::parse(r#""id""#, V0_3).unwrap().0,
        Expr::Object(_),
    ));
    assert!(matches!(
        Selection::parse(r#""id""#, V0_4).unwrap().0,
        Expr::Literal(_),
    ));
    assert!(matches!(
        Selection::parse("id { nested }", V0_4).unwrap().0,
        Expr::Object(_),
    ));
}

#[test]
fn bounded_parser_nesting() {
    let text = format!("{}null{}", "[".repeat(200), "]".repeat(200));
    assert!(Selection::parse(&text, V0_4).is_err());
}
