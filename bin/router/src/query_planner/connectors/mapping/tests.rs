use super::*;
use serde_json::json;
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
        Expr::Fields(_),
    ));
    assert!(matches!(
        Selection::parse(r#""id""#, V0_4).unwrap().0,
        Expr::Literal(_),
    ));
    assert!(matches!(
        Selection::parse("id { nested }", V0_4).unwrap().0,
        Expr::Fields(_),
    ));
}

#[test]
fn bounded_parser_nesting() {
    let text = format!("{}null{}", "[".repeat(200), "]".repeat(200));
    assert!(Selection::parse(&text, V0_4).is_err());
}

#[test]
fn selection_values() {
    for (version, text, input, output, problems) in [
        (
            V0_2,
            "id hidden",
            json!([{"id": 1}, {"id": 2, "hidden": null}]),
            json!([{"id": 1}, {"id": 2, "hidden": null}]),
            1,
        ),
        (
            V0_3,
            "id code: 'code'",
            json!({"id": 1, "code": "EU"}),
            json!({"id": 1, "code": "EU"}),
            0,
        ),
        (
            V0_4,
            "id code: 'code'",
            json!({"id": 1, "code": "EU"}),
            json!({"id": 1, "code": "code"}),
            0,
        ),
        (
            V0_4,
            "id record.data { label }",
            json!({"id": 2, "record": {"data": {"label": "fern"}}}),
            json!({"id": 2, "label": "fern"}),
            0,
        ),
        (
            V0_4,
            "id ...{ packaging: 'box' }",
            json!({"id": 2}),
            json!({"id": 2, "packaging": "box"}),
            0,
        ),
        (V0_4, "id ...$(null)", json!({"id": 2}), json!(null), 0),
        (V0_4, "id age?", json!({"id": 2}), json!({"id": 2}), 0),
        (
            V0_4,
            "id age?",
            json!({"id": 2, "age": null}),
            json!({"id": 2}),
            0,
        ),
        (
            V0_4,
            "$.posts.title",
            json!({"posts": [{"title": "Intro"}, {}]}),
            json!(["Intro", null]),
            1,
        ),
        (
            V0_4,
            "out: unknown ?? nil ?? 'n/a'",
            json!({"nil": null}),
            json!({"out": "n/a"}),
            0,
        ),
        (
            V0_4,
            "out: unknown ?! nil ?! 'n/a'",
            json!({"nil": null}),
            json!({"out": null}),
            0,
        ),
        (V0_4, "out: unknown ?? other", json!({}), json!({}), 2),
        (
            V0_4,
            "$.item { code: $.sku other: @.sku }",
            json!({"sku": "outer", "item": {"sku": "inner"}}),
            json!({"code": "inner", "other": "inner"}),
            0,
        ),
    ] {
        let (value, diagnostics) = Selection::parse(text, version)
            .unwrap()
            .apply(&input, &Variables::default());
        assert_eq!(value, Some(output), "{text}");
        assert_eq!(diagnostics.len(), problems, "{text}: {diagnostics:?}");
    }
}

#[test]
fn projected_problem_paths() {
    let (_, problems) = Selection::parse("titles: $.books.title", V0_4)
        .unwrap()
        .apply(
            &json!({"books": [{"title": "Intro"}, {}]}),
            &Variables::default(),
        );
    assert_eq!(
        problems[0].input_path,
        vec![json!("books"), json!(1), json!("title")]
    );
    assert_eq!(problems[0].output_path, vec![json!("titles"), json!(1)]);
}
