use super::*;
use serde_json::json;
use ConnectVersion::*;

#[test]
fn telemetry_path_template_omits_the_entire_origin() {
    for (url, absolute, expected) in [
        (
            "https://example.test:8443/items/{$args.id}?secret=yes#hidden",
            true,
            "/items/{}",
        ),
        (
            "https://prefix-{$config.host}.test:{$config.port}/items/{$args.id}?secret=yes",
            true,
            "/items/{}",
        ),
        ("https://{$config.host}:8443?secret=/hidden", true, ""),
        ("https://{$config.host}:8443", true, ""),
        ("https://{$config.host}#hidden/path", true, ""),
        ("/items/{$args.id}?secret=yes", false, "/items/{}"),
    ] {
        assert_eq!(
            StringTemplate::parse(url, V0_4)
                .unwrap()
                .telemetry_path_template(absolute),
            expected,
            "{url}"
        );
    }
}

#[test]
fn versioned_grammar() {
    for (version, text, valid) in [
        (V0_1, "id name", true),
        (V0_2, "$.items { id label: 'product-name' }", true),
        (V0_2, "$(false)", true),
        (V0_2, "$(name)", false),
        (V0_3, "$(name)", true),
        (V0_3, "$({name})", false),
        (V0_3, "out: { name }", true),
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
        (V0_4, "...{ id: 123 label: 'seedling' }", false),
        (V0_4, "...a ?? b", false),
        (V0_4, "...[1]", false),
        (V0_4, "...$({ id: 123 label: 'seedling' })", true),
        (V0_4, "x: { a: 1 }.a", false),
        (V0_4, "x: { a: 1 }->echo(@)", false),
        (V0_4, "x: { a: 1 } ?? 2", false),
        (V0_4, "x: $({ a: 1 }).a", true),
        (V0_4, "[1, 2, 3,]", true),
        (V0_4, "[1 2 3]", false),
        (V0_4, "[1, 2 3]", false),
        (V0_4, "out: 1name", false),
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
        (V0_4, "$.a->default(1)", true),
        (V0_4, "$.a->default(1", false),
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
fn pruning_preserves_projected_values() {
    fn project(value: &mut Value, fields: &FieldSet) {
        if fields.0.is_empty() {
            return;
        }
        match value {
            Value::Array(items) => {
                for item in items {
                    project(item, fields);
                }
            }
            Value::Object(object) => object.retain(|name, child| {
                if let Some(nested) = fields.0.get(name) {
                    project(child, nested);
                    true
                } else {
                    name == "__typename"
                }
            }),
            _ => {}
        }
    }

    let vars = Variables::from([
        ("args".into(), json!({"label": "requested"})),
        ("this".into(), json!({"id": "parent"})),
    ]);
    let row = json!({"sku": 1, "title": "fern", "kind": "Plant", "extra": 2});
    let rows = json!([row, {"kind": "Pot", "sku": 2}, null, 3]);
    let mut fields = FieldSet::default();
    fields.select(&["id"]);
    fields.select(&["items", "id"]);
    fields.select(&["items", "label"]);
    for source in [
        "id: sku items: rows { id: sku label: title extra } extra",
        "$.rows { id: sku __typename: kind extra }",
        "items: rows->first { id: sku extra } extra",
        "items: rows->map({id: @.sku, label: @.title, extra: @.extra}) extra",
        "items: rows->map({code: @.sku})->first { id: code } extra",
        "id: $this.id items: { label: $args.label extra } extra",
        "items: rows { ... kind->match(['Plant', {__typename: 'Plant', label: title}], [@, {__typename: 'Pot', id: sku}]) extra }",
        "id: sku ...nested extra",
        "id: sku nested { id: sku extra } extra",
        "id: sku fallback: 'present even on null'",
        "{id: sku, extra: $args.label}",
    ] {
        let full = Selection::parse(source, V0_4).unwrap();
        let pruned = full.prune(&fields);
        for input in [json!({"rows": rows, "nested": row, "sku": 7, "extra": 2}), rows.clone(), Value::Null] {
            let apply = |mapping: &Selection| {
                mapping.apply(&input, &vars, &mut 0).unwrap().map(|mut value| {
                    project(&mut value, &fields);
                    value
                })
            };
            assert_eq!(apply(&pruned), apply(&full), "{source} on {input}");
        }
    }
}

#[test]
fn pruning_skips_unselected_work_and_keeps_whole_leaf_values() {
    let selection = Selection::parse(
        "$.rows { id: sku nested { id title } payload { id title } unused: values->map(@) }",
        V0_4,
    )
    .unwrap();
    let mut fields = FieldSet::default();
    fields.select(&["nested", "title"]);
    fields.select(&["payload", "id"]);
    fields.select(&["payload"]);
    fields.select(&["payload", "title"]);
    assert_eq!(
        selection.prune(&fields),
        Selection::parse("$.rows { nested { title } payload { id title } }", V0_4).unwrap()
    );
}

#[test]
fn large_lists_are_charged_once_even_inside_an_object() {
    let row = json!({"id": 1, "name": "fern", "price": 12});
    let mut input = json!({});
    input["items"] = Value::Array(vec![row; 200_000]);
    for (text, expected) in [
        ("$.items { id name price }", &input["items"]),
        ("items: $.items { id name price }", &input),
    ] {
        let mut problems = 0;
        let value = Selection::parse(text, V0_4)
            .unwrap()
            .apply(&input, &Variables::default(), &mut problems)
            .unwrap();
        assert_eq!(problems, 0);
        assert!(value.as_ref() == Some(expected), "{text}");
    }
}

#[test]
fn template_expressions_cannot_hide_excessive_depth_as_missing_values() {
    let nested = (0..129).fold(Value::Null, |inner, _| Value::Array(vec![inner]));
    let vars = Variables::from([("args".into(), nested)]);
    let template = StringTemplate::parse("/items/{$args.id}", V0_4).unwrap();
    let error = template
        .render(&vars, TemplateMode::Url, &mut 0)
        .unwrap_err();
    assert_eq!(error.reason, "Connector mapping evaluation limit exceeded");
}

#[test]
fn repeated_input_copies_and_string_builders_are_bounded() {
    let input = json!({"rows": vec![0; 1024], "text": "x".repeat(65536)});
    for text in [
        "$.rows->map($)",
        "$.rows->joinNotNull($.text)",
        "$.rows->map($.text->jsonStringify)",
    ] {
        let selection = Selection::parse(text, V0_4).unwrap();
        assert!(
            selection
                .apply(&input, &Variables::default(), &mut 0)
                .is_err(),
            "{text}"
        );
    }
}

#[test]
fn repeated_local_copies_are_bounded() {
    let mut text = String::from("$->as($a0, {x: 1})");
    for i in 0..25 {
        text.push_str(&format!("->as($a{}, {{p: $a{i}, q: $a{i}}})", i + 1));
    }
    text.push_str("->echo($a25)");
    let selection = Selection::parse(&text, V0_4).unwrap();
    assert_eq!(selection.output_shape(), OutputShape::Unknown);
    let mut problems = 0;
    assert_eq!(
        selection.apply(&Value::Null, &Variables::default(), &mut problems),
        Err("Connector mapping evaluation limit exceeded")
    );
    assert!(problems > 0);
}

#[test]
fn flat_paths_and_derived_shapes_are_bounded() {
    for step in [".x", "->map(@)"] {
        assert!(Selection::parse(&format!("${}", step.repeat(5000)), V0_4).is_err());
    }
    let text = format!("${}", "->echo([@])".repeat(40));
    let nested = Selection::parse(&format!("$({text}){}", "->echo([@])".repeat(40)), V0_4).unwrap();
    assert_eq!(nested.output_shape(), OutputShape::Unknown);

    let array = format!("{}1{}", "[".repeat(20), "]".repeat(20));
    let text = format!(
        "$->as($a, {array}) {{ {} x: 1 {} }}",
        "x: $a { ".repeat(20),
        "}".repeat(20)
    );
    let selection = Selection::parse(&text, V0_4).unwrap();
    assert_eq!(selection.output_shape(), OutputShape::Unknown);
    assert!(selection
        .apply(&Value::Null, &Variables::default(), &mut 0)
        .is_err());
}

#[test]
fn bounded_parser_nesting() {
    let text = format!("{}null{}", "[".repeat(200), "]".repeat(200));
    assert!(Selection::parse(&text, V0_4).is_err());
}

#[test]
fn selection_values() {
    let nested = json!({"items": [{"name": "a"}], "name": "outer"});
    for (version, text, input, output, problems) in [
        (
            V0_4,
            "$.items->map({ out: { name } outer: name })",
            nested.clone(),
            json!([{"out": {"name": "a"}, "outer": "outer"}]),
            0,
        ),
        (
            V0_4,
            "$.items->map(@->echo([{ k: { name } }]))",
            nested.clone(),
            json!([[{"k": {"name": "a"}}]]),
            0,
        ),
        (
            V0_4,
            "$.items->match([@, { out: { name } }])",
            nested,
            json!({"out": [{"name": "a"}]}),
            0,
        ),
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
            "id ...$({ packaging: 'box' })",
            json!({"id": 2}),
            json!({"id": 2, "packaging": "box"}),
            0,
        ),
        (
            V0_4,
            "item: { id } ...$({ item: { count: 1 } }) item: { name }",
            json!({"id": 2, "name": "fern"}),
            json!({"item": {"id": 2, "count": 1, "name": "fern"}}),
            0,
        ),
        (
            V0_4,
            "id ...$(null) unknown",
            json!({"id": 2}),
            json!(null),
            1,
        ),
        (V0_4, "{ $.id }", json!({"id": 2}), json!(2), 1),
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
        let mut count = 0;
        let value = Selection::parse(text, version)
            .unwrap()
            .apply(&input, &Variables::default(), &mut count)
            .unwrap();
        assert_eq!(value, Some(output), "{text}");
        assert_eq!(count, problems, "{text}");
    }
}

#[test]
fn unknown_arrow_method_only_fails_the_evaluated_path() {
    let mut problems = 0;
    let value = Selection::parse("name id: data.first->id", V0_3)
        .unwrap()
        .apply(
            &json!({"name": "fern", "data": {"first": {"id": "one"}}}),
            &Variables::default(),
            &mut problems,
        )
        .unwrap();
    assert_eq!(value, Some(json!({"name": "fern"})));
    assert_eq!(problems, 1);
}

#[test]
fn public_method_examples() {
    let input = json!({"markup": "<a>", "codec": "json", "count": 2, "items": [{"name": "one", "ok": false}, {"name": "two", "ok": true}]});
    let vars = Variables::from([("args".into(), json!({"unit": "m"}))]);
    for (text, expected) in [
        (
            "$.items->map({value: @.name count: $.count unit: $args.unit})",
            json!([{"value": "one", "count": 2, "unit": "m"}, {"value": "two", "count": 2, "unit": "m"}]),
        ),
        ("$.count->map(@)", json!([2])),
        ("$.items->filter(@.ok).name", json!(["two"])),
        ("$.items->find(@.ok).name", json!("two")),
        (
            "$.count->as($saved)->echo('replaced')->echo($saved)",
            json!(2),
        ),
        ("$.count->match([1, 'one'], [@, 'other'])", json!("other")),
        ("'1'->jsonParse", json!(1)),
        ("1->jsonStringify", json!("1")),
        ("'ab>é'->encode('base64')", json!("YWI+w6k=")),
        ("'ab>é'->encode('base64url')", json!("YWI-w6k")),
        ("' YWI-\\nw6k='->decode('base64')", json!("ab>é")),
        ("'YWI+w6k'->decode('base64url')", json!("ab>é")),
        ("'w58_eg'->decode('base64url')", json!("ß?z")),
        ("null->encode('json')", json!("null")),
        ("{ count: 2 }->encode('json')", json!(r#"{"count":2}"#)),
        ("'[2, null]'->decode('json')", json!([2, null])),
        ("$.count->encode($.codec)", json!("2")),
        ("'Éclair'->first", json!("É")),
        ("'bread'->last", json!("d")),
        ("[1, 2, 3]->slice(1, 2)", json!([2])),
        ("[1, 2, 3]->get(-1)", json!(3)),
        ("{ a: 2 b: 3 }->entries.key", json!(["a", "b"])),
        ("'héllo'->size", json!(5)),
        ("'héllo'->slice(0, 2)", json!("hé")),
        ("'héllo'->slice(-1, 2)", json!("hé")),
        ("'héllo'->slice(2)", json!("llo")),
        ("'héllo'->get(1)", json!("é")),
        ("'héllo'->get(-4)", json!("é")),
        ("[1, null, 'm']->joinNotNull('-')", json!("1-m")),
        ("true->and(true, false, @.notRead)", json!(false)),
        ("false->or(false, true, @.notRead)", json!(true)),
        ("true->not", json!(false)),
        ("{ x: 2 }->eq({x: 2})", json!(true)),
        ("2->ne('2')", json!(true)),
        ("3->gt(2, 4)", json!(true)),
        ("3->gte(3, 4)", json!(true)),
        ("3->lt(4, 2)", json!(true)),
        ("3->lte(3, 2)", json!(true)),
        ("2->in([1, 2.0])", json!(true)),
        ("[1, 2, 3]->contains(2)", json!(true)),
        (
            "2->gte(2)->and($(3)->gt(2), $(3)->lte(3), $(2)->lt(3))",
            json!(true),
        ),
        (
            "2->mul(2, 3)->add(3, 5)->sub(1, 2)->mod(5)->div(2)",
            json!(1.0),
        ),
        ("'f'->parseInt(16)->toString", json!("15")),
        ("'  a,é,b  '->trim->split(',', 2)", json!(["a", "é"])),
        ("'  a  '->trimStart", json!("a  ")),
        ("'  a  '->trimEnd", json!("  a")),
        (
            r#"'{"sea_level":[{"AIR_TEMP":2}]}'->jsonParse->keysToCamelCaseDeep"#,
            json!({"seaLevel": [{"airTemp": 2}]}),
        ),
        (
            "{ WATER_TEMP: 2 }->keysToCamelCase->jsonStringify",
            json!(r#"{"waterTemp":2}"#),
        ),
    ] {
        let mut problems = 0;
        let actual = Selection::parse(text, V0_4)
            .unwrap()
            .apply(&input, &vars, &mut problems)
            .unwrap();
        assert_eq!(problems, 0, "{text}");
        assert_eq!(actual, Some(expected), "{text}");
    }
}

#[test]
fn parse_int_saturates_numbers_but_not_strings() {
    let decimal = Selection::parse("$->parseInt", V0_4).unwrap();
    let binary = Selection::parse("$->parseInt(2)", V0_4).unwrap();
    for (selection, input, expected) in [
        (&decimal, json!(u64::MAX), Some(i64::MAX)),
        (&decimal, json!(1e25), Some(i64::MAX)),
        (&decimal, json!(-1e25), Some(i64::MIN)),
        (
            &decimal,
            json!(9_007_199_254_740_993_i64),
            Some(9_007_199_254_740_993),
        ),
        (&decimal, json!("9223372036854775808"), None),
        (&decimal, json!("-9223372036854775809"), None),
        (&decimal, json!(false), None),
        (&binary, json!(-101.75), Some(-5)),
        (&binary, json!(u64::MAX), None),
    ] {
        let mut problems = 0;
        let value = selection
            .apply(&input, &Variables::default(), &mut problems)
            .unwrap();
        assert_eq!(value, expected.map(Value::from), "{input}");
        assert_eq!(problems, usize::from(expected.is_none()), "{input}");
    }
}

#[test]
fn overlays_inherit_variables_without_changing_sibling_calls() {
    let base = Variables::from([
        ("context".into(), json!({"currency": "EUR"})),
        ("args".into(), json!({"id": 1})),
    ]);
    let args = json!({"id": 2});
    let mut call = base.overlay();
    call.insert_borrowed("args".into(), &args);
    let selection = Selection::parse("id: $args.id currency: $context.currency", V0_4).unwrap();
    for (vars, id) in [(call, 2), (base.overlay(), 1)] {
        assert_eq!(
            selection.apply(&Value::Null, &vars, &mut 0).unwrap(),
            Some(json!({"id": id, "currency": "EUR"}))
        );
    }
}

#[test]
fn as_can_shadow_an_external_variable_for_the_rest_of_the_path() {
    let selection = Selection::parse(
        "local: 1->as($args)->echo($args) derived: $this.product->as($args)->echo($args.sku) original: $args.id",
        V0_4,
    )
    .unwrap();
    let vars = Variables::from([
        ("args".into(), json!({"id": 7})),
        ("this".into(), json!({"product": {"sku": "fern"}})),
    ]);
    let mut problems = 0;
    let output = selection.apply(&Value::Null, &vars, &mut problems).unwrap();
    assert_eq!(problems, 0);
    assert_eq!(
        output,
        Some(json!({"local": 1, "derived": "fern", "original": 7}))
    );
    assert_eq!(
        selection.output_shape(),
        OutputShape::Object(
            [
                ("local".into(), OutputShape::Integer),
                ("derived".into(), OutputShape::Unknown),
                ("original".into(), OutputShape::Unknown),
            ]
            .into(),
        )
    );
    assert_eq!(
        selection.variable_paths(),
        [
            VariablePath {
                variable: "args".into(),
                path: vec!["id".into()]
            },
            VariablePath {
                variable: "this".into(),
                path: vec!["product".into(), "sku".into()]
            },
        ]
        .into(),
    );
}

#[test]
fn method_problems_do_not_replace_successful_results() {
    let input = json!({"label": "plant"});
    let mut problems = 0;
    let value = Selection::parse(
        "out: $(null->withError({message: 'not available' extensions: {code: 'MISSING'}}) ?? label->withWarning({fallback: @}))",
        V0_4,
    ).unwrap().apply(&input, &Variables::default(), &mut problems).unwrap();
    assert_eq!(value, Some(json!({"out": "plant"})));
    assert_eq!(problems, 1);
}

#[test]
fn public_method_failures() {
    for method in [
        "jsonParse",
        "jsonStringify",
        "eq",
        "ne",
        "in",
        "contains",
        "gt",
        "gte",
        "lt",
        "lte",
    ] {
        let selection = Selection::parse(&format!("$->{method}(true, false)"), V0_4).unwrap();
        assert_eq!(selection.output_shape(), OutputShape::Missing);
    }
    for (text, expected, count) in [
        ("1->as(@)", Some(json!(1)), 1),
        ("1->echo()", None, 1),
        ("[1]->map()", None, 1),
        ("'a'->match(['b', 1], [2])", None, 1),
        ("'a'->first()", None, 1),
        ("1->last", Some(json!(1)), 1),
        ("'héllo'->get(5)", None, 1),
        ("'héllo'->get(-6)", None, 1),
        ("true->size", None, 1),
        ("[1]->entries", None, 1),
        ("[1]->get(5)", None, 1),
        ("[1]->joinNotNull(0)", None, 1),
        ("[1, 2]->filter(@)", None, 2),
        ("[1, 2]->find(@)", None, 1),
        ("1->eq()", None, 1),
        ("1->eq(1, 2)", None, 1),
        ("1->ne(2, 1)", None, 1),
        ("1->in([1], [2])", None, 1),
        ("[1]->contains(1, 2)", None, 1),
        ("1->ne()", None, 1),
        ("1->gt('1')", None, 1),
        ("1->gte('1')", None, 1),
        ("1->lt('1')", None, 1),
        ("1->lte('1')", None, 1),
        ("1->not", None, 1),
        ("true->and(1)", Some(json!(true)), 1),
        ("false->or", None, 1),
        ("1->in(1)", None, 1),
        ("1->contains(1)", None, 1),
        ("9223372036854775807->add(1)", None, 1),
        ("1->sub('1')", None, 1),
        ("'1'->mul(2)", None, 1),
        ("1->div(0)", None, 1),
        ("1->mod(0)", None, 1),
        ("[1]->toString", None, 1),
        ("'12'->parseInt(1)", None, 1),
        ("'12'->parseInt(10, 16)", None, 1),
        ("'a'->jsonParse", None, 1),
        ("'1'->jsonParse()", None, 1),
        ("1->jsonStringify()", None, 1),
        ("'x'->encode", None, 1),
        ("'x'->decode('json', 'base64')", None, 1),
        ("'x'->encode('BASE64')", None, 1),
        ("'x'->decode(false)", None, 1),
        ("'x'->decode($?)", None, 0),
        ("false->encode('base64')", None, 1),
        ("42->decode('base64url')", None, 1),
        ("'a'->decode('json')", None, 1),
        ("'%%%%'->decode('base64')", None, 1),
        ("'/w=='->decode('base64url')", None, 1),
        ("1->jsonStringify(true)", None, 1),
        (
            "{ water_temp: 1 WATER_TEMP: 2 }->keysToCamelCase",
            Some(json!({"waterTemp": 2})),
            1,
        ),
        ("[{}]->keysToCamelCaseDeep", None, 1),
        ("'abc'->split(',', 1, 2)", None, 1),
        ("1->trim", None, 1),
        ("1->trimStart", None, 1),
        ("1->trimEnd", None, 1),
        ("1->withError({message: 0})", Some(json!(1)), 1),
        (
            "1->withError({message: 'bad' extensions: []})",
            Some(json!(1)),
            1,
        ),
        ("1->withWarning()", None, 1),
    ] {
        let mut problems = 0;
        let value = Selection::parse(text, V0_4)
            .unwrap()
            .apply(&Value::Null, &Variables::default(), &mut problems)
            .unwrap();
        assert_eq!(value, expected, "{text}");
        assert_eq!(problems, count, "{text}");
    }
}

#[test]
fn templates_render_only_scalar_holes_and_escape_dynamic_urls() {
    let vars = Variables::from([(
        "args".into(),
        json!({"slug": "a/b?x=é%20", "parts": ["A", "B"], "empty": null}),
    )]);
    let template = StringTemplate::parse("/v1/{$args.slug}\n?q={$args.parts->joinNotNull(',')}&fixed=%2F&nil={$args.empty}&missing={$args.missing}", V0_4).unwrap();
    let mut problems = 0;
    let url = template
        .render(&vars, TemplateMode::Url, &mut problems)
        .unwrap();
    assert_eq!(
        url,
        "/v1/a%2Fb%3Fx%3D%C3%A9%2520?q=A%2CB&fixed=%2F&nil=&missing="
    );
    assert_eq!(problems, 1);
    let value = StringTemplate::parse(
        "Bearer {$args.slug # note}\t/\n{$({ value: 'ok' }).value}",
        V0_4,
    )
    .unwrap()
    .render(&vars, TemplateMode::Header, &mut 0)
    .unwrap();
    assert_eq!(value, "Bearer a/b?x=é%20/ok");
    assert!(StringTemplate::parse("{$('unterminated)}", V0_4).is_err());
    assert!(StringTemplate::parse("{$args.parts}", V0_4)
        .unwrap()
        .render(&vars, TemplateMode::Header, &mut 0)
        .is_err());
    assert!(StringTemplate::parse("{$args.parts", V0_4).is_err());
    assert!(StringTemplate::parse("x{$args.parts | 0}", V0_4).is_err());
}

#[test]
fn template_braces_inside_strings_are_literal() {
    for (source, expected) in [
        (r#"/q?s={$("}")}"#, "/q?s=%7D"),
        ("{$({ value: '}' }).value}", "%7D"),
        (r#"{$('\'{')}{$("\"}")}"#, "%27%7B%22%7D"),
        (r#"{$('é\\')}{$('{')}"#, "%C3%A9%5C%7B"),
        ("{$('x') # don't quote}/{$('y')}", "x/y"),
        ("{$( # ' \n 'a}b')}", "a%7Db"),
    ] {
        let template = StringTemplate::parse(source, V0_4).unwrap();
        let mut problems = 0;
        let value = template
            .render(&Variables::default(), TemplateMode::Url, &mut problems)
            .unwrap();
        assert_eq!(value, expected, "{source}");
        assert_eq!(problems, 0, "{source}");
    }
}

#[test]
fn selection_shapes_keep_known_fields_and_alternatives() {
    use OutputShape::*;
    let id = Object([("id".into(), Unknown)].into());
    for (text, expected) in [
        ("$->encode('json')", Text),
        ("$->decode('base64')", Text),
        ("$->decode('json')", Unknown),
        ("$->decode($args.codec)", Unknown),
        ("$->decode('bogus')", Missing),
        ("id ...$.inner", id.clone()),
        ("...$.inner id", id.clone()),
        ("id ...inner?", id.clone()),
        ("$.a { id ...$.b }", id.clone()),
        ("id gone: $(null)?", id),
        (
            "null ?? { fallback: true }",
            Object([("fallback".into(), Boolean)].into()),
        ),
        ("@ ?? 1", OneOf(vec![Unknown, Integer])),
        ("[@, null]", Array(Box::new(OneOf(vec![Unknown, Null])))),
    ] {
        assert_eq!(
            Selection::parse(text, V0_4).unwrap().output_shape(),
            expected,
            "{text}"
        );
    }
}

#[test]
fn camel_case_key_collisions_have_unknown_shape() {
    let selection = Selection::parse(
        "$({ foo_bar: { name: 'fern' }, FOO_BAR: { id: 1 } })->keysToCamelCase",
        V0_4,
    )
    .unwrap();
    assert_eq!(
        selection.output_shape(),
        OutputShape::Object([("fooBar".into(), OutputShape::Unknown)].into())
    );
    let mut problems = 0;
    assert_eq!(
        selection
            .apply(&Value::Null, &Variables::default(), &mut problems)
            .unwrap(),
        Some(json!({"fooBar": {"id": 1}}))
    );
    assert_eq!(problems, 1);
}

#[test]
fn selection_shapes_keep_abstract_branches_separate() {
    use OutputShape::*;
    let selection = Selection::parse(
        "$.items->map(@ { id ... medium->match(['audio', {__typename: 'Recording' minutes}], ['paper', {__typename: 'Book' author { name }}], [@, null]) })",
        V0_4,
    ).unwrap();
    let Array(item) = selection.output_shape() else {
        panic!("expected an array shape");
    };
    let OneOf(variants) = *item else {
        panic!("expected separate abstract branches: {item:?}");
    };
    let mut fields = std::collections::BTreeMap::new();
    for variant in variants {
        if let Object(object) = variant {
            let StringLiteral(name) = &object["__typename"] else {
                panic!("typename must be statically known");
            };
            assert!(object.contains_key("id"));
            fields.insert(name.clone(), object);
        } else {
            assert_eq!(variant, Null);
        }
    }
    assert!(fields["Recording"].contains_key("minutes"));
    assert!(!fields["Recording"].contains_key("author"));
    assert_eq!(
        fields["Book"]["author"],
        Object([("name".into(), Unknown)].into())
    );
}

#[test]
fn consumed_variables_are_reported_even_if_their_values_are_discarded() {
    let selection = Selection::parse("const: $this.id->echo('constant') other: $args.input->as($x, @.sku)->echo(@.name) direct: $args.input", V0_4).unwrap();
    let paths = selection.variable_paths();
    for expected in [
        VariablePath {
            variable: "this".into(),
            path: vec!["id".into()],
        },
        VariablePath {
            variable: "args".into(),
            path: vec!["input".into(), "sku".into()],
        },
        VariablePath {
            variable: "args".into(),
            path: vec!["input".into(), "name".into()],
        },
        VariablePath {
            variable: "args".into(),
            path: vec!["input".into()],
        },
    ] {
        assert!(
            paths.contains(&expected),
            "missing {expected:?} from {paths:?}"
        );
    }
}

#[test]
fn caller_supplies_all_external_namespaces() {
    let variables = Variables::from([
        ("args".into(), json!({"id": 42})),
        ("this".into(), json!({"user": {"id": "u"}})),
        ("batch".into(), json!([{"id": "a"}, {"id": "b"}])),
        ("status".into(), json!(200)),
        (
            "request".into(),
            json!({"headers": {"x-client": ["mobile"]}}),
        ),
        (
            "response".into(),
            json!({"headers": {"x-rate-limit": ["50"]}}),
        ),
        ("env".into(), json!({"REGION": "EU"})),
        ("context".into(), json!({"account": "sample"})),
        ("config".into(), json!({"enabled": true})),
    ]);
    let selection = Selection::parse("product: $args.id user: $this.user.id ids: $batch.id ok: $status->eq(200) client: $request.headers.'x-client'->first rateLimit: $response.headers.'x-rate-limit'->first->parseInt region: $env.REGION account: $context.account enabled: $config.enabled", V0_3).unwrap();
    let mut problems = 0;
    let output = selection
        .apply(&json!(null), &variables, &mut problems)
        .unwrap();
    assert_eq!(
        output,
        Some(
            json!({"product": 42, "user": "u", "ids": ["a", "b"], "ok": true, "client": "mobile", "rateLimit": 50, "region": "EU", "account": "sample", "enabled": true})
        )
    );
    assert_eq!(problems, 0);
    let missing = Selection::parse("$env.NOT_PROVIDED", V0_3)
        .unwrap()
        .apply(&json!(null), &variables, &mut problems)
        .unwrap();
    assert_eq!(missing, None);
    assert_eq!(problems, 1);
}

#[test]
fn input_dependencies_follow_selections_and_local_bindings() {
    let selection = Selection::parse(
        "id: $this.product?.id product: $this.product { sku region: location.region } params: $batch->map(@.name) alt: $args.input->as($key)->echo($key.'offer-id') configured: $env.TOKEN",
        V0_4,
    ).unwrap();
    let paths = selection.variable_paths();
    assert_eq!(
        paths
            .iter()
            .map(|p| (
                p.variable.as_str(),
                p.path.iter().map(String::as_str).collect::<Vec<_>>()
            ))
            .collect::<Vec<_>>(),
        vec![
            ("args", vec!["input", "offer-id"]),
            ("batch", vec!["name"]),
            ("env", vec!["TOKEN"]),
            ("this", vec!["product", "id"]),
            ("this", vec!["product", "location", "region"]),
            ("this", vec!["product", "sku"]),
        ]
    );
}

#[test]
fn variable_paths_flag_header_lookups_without_literal_names() {
    for namespace in ["request", "response"] {
        for (key, expected) in [("$('x-tag')", Some(namespace)), ("'x-tag'", None)] {
            let expression = format!("${namespace}.headers->get({key})");
            let selection = Selection::parse(&expression, V0_4).unwrap();
            assert_eq!(
                selection
                    .variable_paths()
                    .iter()
                    .find_map(VariablePath::unnamed_header_namespace),
                expected,
                "{expression}"
            );
        }
    }
}

#[test]
fn missing_values_inside_paths_count_once() {
    let input = json!({"books": [{"title": "Intro"}, {}]});
    let vars = Variables::from([("args".into(), input.clone())]);
    for (text, expected) in [
        ("$args.books->echo(@).title", Some(json!(["Intro", null]))),
        (
            "$.books->first { title missing: $.details?.name extra: @.extra }",
            Some(json!({"title": "Intro"})),
        ),
        ("$.books->first->echo($.missing)", None),
    ] {
        let mut problems = 0;
        let value = Selection::parse(text, V0_4)
            .unwrap()
            .apply(&input, &vars, &mut problems)
            .unwrap();
        assert_eq!(value, expected, "{text}");
        assert_eq!(problems, 1, "{text}");
    }
}
