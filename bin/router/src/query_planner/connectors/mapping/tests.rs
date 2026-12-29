use super::*;
use hive_federation_composition::connectors::ConnectVersion::*;
use serde_json::{json, Value};

use super::test_values::{input, to_test_value, variables, ApplyToTestValue};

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

    let vars = variables([
        ("args", json!({"label": "requested"})),
        ("this", json!({"id": "parent"})),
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
                mapping.apply_to(&input, &vars, &mut 0).unwrap().map(|mut value| {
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
            .apply_to(&input, &variables([]), &mut problems)
            .unwrap();
        assert_eq!(problems, 0);
        assert!(value.as_ref() == Some(expected), "{text}");
    }
}

#[test]
fn template_expressions_cannot_hide_excessive_depth_as_missing_values() {
    let nested = (0..129).fold(sonic_rs::Value::new_null(), |inner, _| vec![inner].into());
    let mut vars = variables([]);
    vars.insert("args", At::Doc(Box::leak(Box::new(nested))));
    let template = StringTemplate::parse("/items/{$args.id}", V0_4).unwrap();
    let error = template
        .render(&vars, TemplateMode::Url, &mut 0)
        .unwrap_err();
    assert_eq!(error.reason, "Connector mapping evaluation limit exceeded");
}

#[test]
fn repeated_input_copies_and_string_builders_are_bounded() {
    let input = json!({"rows": vec![0; 1025], "text": "x".repeat(65536)});
    for text in [
        "$.rows->map($)",
        "$.rows->joinNotNull($.text)",
        "$.rows->map($.text->jsonStringify)",
    ] {
        let selection = Selection::parse(text, V0_4).unwrap();
        assert!(
            selection.apply_to(&input, &variables([]), &mut 0).is_err(),
            "{text}"
        );
    }
}

#[test]
fn reading_a_list_for_every_row_is_not_charged_as_a_copy() {
    let ids: Vec<_> = (0..1500).collect();
    let input = json!({"ids": ids, "last": [1499]});
    for text in [
        "$.ids->filter(@->in($.ids))->size",
        "$.ids->filter(@->as($id)->echo($.ids->contains($id)))->size",
        "$.ids->map($(@)->as($id)->echo($.ids->find(@->eq($id))))->size",
        "$.ids->map($.ids->as($all)->echo($all->last))->size",
    ] {
        let mut problems = 0;
        let value =
            Selection::parse(text, V0_4)
                .unwrap()
                .apply_to(&input, &variables([]), &mut problems);
        assert_eq!((value, problems), (Ok(Some(json!(1500))), 0), "{text}");
    }
}

#[test]
fn work_that_copies_nothing_is_bounded() {
    let ids: Vec<_> = (0..20_000).collect();
    let list = format!("[0{}]", ",0".repeat(500));
    let input =
        json!({"ids": ids, "text": "x".repeat(1 << 20), "list": list, "rows": vec![ids; 2]});
    for text in [
        "$.ids->filter($.ids->contains(-1))",
        "$.ids->filter(@->eq(-1)->or(@->in($.ids->slice(1))))",
        "$.ids->filter($.ids->find(@->eq(-1)) ?? false)",
        "$.ids->filter($.ids->filter(@->eq(-1))->size->eq(1))",
        "$.ids->filter($.rows->first->eq($.rows->last))",
        "$.ids->filter($.text->size->eq(0))",
        "$.ids->filter($.text->trim->eq(''))",
        "$.ids->filter($.text->jsonParse ?? false)",
        "$.ids->filter($.text->gt($.text))",
        "$.ids->filter($.ids->slice(1)->size->eq(0))",
        "$.ids->filter($.list->jsonParse->size->eq(0))",
    ] {
        let selection = Selection::parse(text, V0_4).unwrap();
        let result = selection.apply_to(&input, &variables([]), &mut 0);
        assert!(result.is_err(), "{text}");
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
    assert_eq!(selection.output_shape(), Err(ShapeError::TooLarge));
    let mut problems = 0;
    assert_eq!(
        selection.apply_to(&Value::Null, &variables([]), &mut problems),
        Err("Connector mapping evaluation limit exceeded")
    );
    assert!(problems > 0);
}

#[test]
fn nested_copies_of_a_deep_local_are_bounded() {
    let array = format!("{}1{}", "[".repeat(20), "]".repeat(20));
    let text = format!(
        "$->as($a, {array}) {{ {} x: 1 {} }}",
        "x: $a { ".repeat(20),
        "}".repeat(20)
    );
    let selection = Selection::parse(&text, V0_4).unwrap();
    assert!(selection
        .apply_to(&Value::Null, &variables([]), &mut 0)
        .is_err());
}

#[test]
fn identity_event_selection_borrows_the_input() {
    let selection = Selection::parse("$", V0_4).unwrap();
    let At::Doc(document) = input(&json!({"data": [1, 2]})) else {
        unreachable!()
    };
    assert!(matches!(
        selection.apply_event(At::Doc(document), &variables([])),
        Some(Json::Doc(value)) if std::ptr::eq(value, document)
    ));
}

#[test]
fn events_preserve_nullable_objects_and_list_items() {
    let selection = Selection::parse("id instrument { id } instruments { id }", V0_4).unwrap();
    for event in [
        json!({"id": 1, "instrument": null}),
        json!({"id": 1}),
        json!({"id": 1, "instruments": [null, {"id": 2}]}),
    ] {
        let output = selection.apply_event(input(&event), &variables([]));
        assert_eq!(output.as_ref().map(to_test_value), Some(event));
    }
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
            .apply_to(&input, &variables([]), &mut count)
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
        .apply_to(
            &json!({"name": "fern", "data": {"first": {"id": "one"}}}),
            &variables([]),
            &mut problems,
        )
        .unwrap();
    assert_eq!(value, Some(json!({"name": "fern"})));
    assert_eq!(problems, 1);
}

#[test]
fn public_method_examples() {
    let input = json!({"markup": "<a>", "codec": "json", "count": 2, "items": [{"name": "one", "ok": false}, {"name": "two", "ok": true}]});
    let vars = variables([("args", json!({"unit": "m"}))]);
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
            .apply_to(&input, &vars, &mut problems)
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
            .apply_to(&input, &variables([]), &mut problems)
            .unwrap();
        assert_eq!(value, expected.map(Value::from), "{input}");
        assert_eq!(problems, usize::from(expected.is_none()), "{input}");
    }
}

#[test]
fn overlays_inherit_variables_without_changing_sibling_calls() {
    let base = variables([
        ("context", json!({"currency": "EUR"})),
        ("args", json!({"id": 1})),
    ]);
    let args = json!({"id": 2});
    let mut call = base.overlay(base.documents);
    call.insert("args", input(&args));
    let selection = Selection::parse("id: $args.id currency: $context.currency", V0_4).unwrap();
    for (vars, id) in [(call, 2), (base.overlay(base.documents), 1)] {
        assert_eq!(
            selection.apply_to(&Value::Null, &vars, &mut 0).unwrap(),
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
    let vars = variables([
        ("args", json!({"id": 7})),
        ("this", json!({"product": {"sku": "fern"}})),
    ]);
    let mut problems = 0;
    let output = selection
        .apply_to(&Value::Null, &vars, &mut problems)
        .unwrap();
    assert_eq!(problems, 0);
    assert_eq!(
        output,
        Some(json!({"local": 1, "derived": "fern", "original": 7}))
    );
    assert_eq!(
        selection.output_shape().unwrap(),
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
    ).unwrap().apply_to(&input, &variables([]), &mut problems).unwrap();
    assert_eq!(value, Some(json!({"out": "plant"})));
    assert_eq!(problems, 1);
}

#[test]
fn public_method_failures() {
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
            .apply_to(&Value::Null, &variables([]), &mut problems)
            .unwrap();
        assert_eq!(value, expected, "{text}");
        assert_eq!(problems, count, "{text}");
    }
}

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
fn templates_render_only_scalar_holes_and_escape_dynamic_urls() {
    let vars = variables([(
        "args",
        json!({"slug": "a/b?x=é%20", "parts": ["A", "B"], "empty": null}),
    )]);
    let template = StringTemplate::parse(
        "/v1/{$args.slug}\n?q={$args.parts->joinNotNull(',')}&fixed=%2F&nil={$args.empty}&missing={$args.missing}",
        V0_4,
    )
    .unwrap();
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
    assert!(StringTemplate::parse("{$args.parts}", V0_4)
        .unwrap()
        .render(&vars, TemplateMode::Header, &mut 0)
        .is_err());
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
            .render(&variables([]), TemplateMode::Url, &mut problems)
            .unwrap();
        assert_eq!(value, expected, "{source}");
        assert_eq!(problems, 0, "{source}");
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
        selection.output_shape().unwrap(),
        OutputShape::Object([("fooBar".into(), OutputShape::Unknown)].into())
    );
    let mut problems = 0;
    assert_eq!(
        selection
            .apply_to(&Value::Null, &variables([]), &mut problems)
            .unwrap(),
        Some(json!({"fooBar": {"id": 1}}))
    );
    assert_eq!(problems, 1);
}

#[test]
fn caller_supplies_all_external_namespaces() {
    let variables = variables([
        ("args", json!({"id": 42})),
        ("this", json!({"user": {"id": "u"}})),
        ("batch", json!([{"id": "a"}, {"id": "b"}])),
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
        .apply_to(&json!(null), &variables, &mut problems)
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
        .apply_to(&json!(null), &variables, &mut problems)
        .unwrap();
    assert_eq!(missing, None);
    assert_eq!(problems, 1);
}

#[test]
fn missing_values_inside_paths_count_once() {
    let input = json!({"books": [{"title": "Intro"}, {}]});
    let vars = variables([("args", input.clone())]);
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
            .apply_to(&input, &vars, &mut problems)
            .unwrap();
        assert_eq!(value, expected, "{text}");
        assert_eq!(problems, 1, "{text}");
    }
}

/// Evaluates a mapping on JSON text, and returns the output as text with the problem count.
fn apply_to_text(mapping: &str, json: &str) -> (Option<String>, usize) {
    let mapping = Selection::parse(mapping, V0_4).unwrap();
    let input = sonic_rs::from_str(json).unwrap();
    let documents = Documents::new();
    let mut problems = 0;
    let output = mapping
        .apply(At::Doc(&input), &Variables::new(&documents), &mut problems)
        .unwrap();
    let output = output.map(|output| sonic_rs::to_string(&output).unwrap());
    (output, problems)
}

#[test]
fn output_keeps_the_order_of_keys() {
    let input = r#"{"z": 1, "a": {"y": 3, "b": 2}, "text": "{\"z\":3,\"a\":2}"}"#;
    for (mapping, output) in [
        ("$.a", r#"{"y":3,"b":2}"#),
        ("$.a->jsonStringify", r#""{\"y\":3,\"b\":2}""#),
        ("m: a k: z", r#"{"m":{"y":3,"b":2},"k":1}"#),
        (
            "$.a->entries",
            r#"[{"key":"y","value":3},{"key":"b","value":2}]"#,
        ),
        ("$.text->jsonParse", r#"{"z":3,"a":2}"#),
        (
            "... $({x: 1, a: {n: 1}}) ... $({a: {m: 2}, x: 3, b: 4})",
            r#"{"x":3,"a":{"n":1,"m":2},"b":4}"#,
        ),
    ] {
        assert_eq!(
            apply_to_text(mapping, input),
            (Some(output.to_owned()), 0),
            "{mapping}"
        );
    }
}

#[test]
fn key_collisions_are_found_in_large_objects() {
    let fields: Vec<_> = (0..200).map(|n| format!(r#""some_key_{n}":{n}"#)).collect();
    let input = format!(r#"{{{},"someKey_5":-5}}"#, fields.join(","));
    let expected = fields.join(",").replace("some_key_", "someKey");
    let expected = expected.replace(r#""someKey5":5,"#, r#""someKey5":-5,"#);
    assert_eq!(
        apply_to_text("$->keysToCamelCase", &input),
        (Some(format!("{{{expected}}}")), 1)
    );
}

#[test]
fn numbers_are_read_and_written_like_before() {
    for (number, written) in [
        ("1", "1"),
        ("1.0", "1.0"),
        ("1.50", "1.5"),
        ("1E2", "100.0"),
        ("18446744073709551615", "18446744073709551615"),
        ("-9223372036854775808", "-9223372036854775808"),
        ("18446744073709551616", "1.8446744073709552e+19"),
        ("0.1", "0.1"),
        ("1e-7", "1e-7"),
        ("5e-324", "5e-324"),
        ("1.7976931348623157e308", "1.7976931348623157e+308"),
    ] {
        let written = Some(written.to_owned());
        assert_eq!(apply_to_text("$", number), (written.clone(), 0));
        let text = format!("\"{number}\"");
        assert_eq!(apply_to_text("$->jsonParse", &text), (written, 0));
    }
    // `eq` compares by value, `match` doesn't
    let one = |mapping| apply_to_text(mapping, "1").0.unwrap();
    assert_eq!(one("$->eq(1.0)"), "true");
    assert_eq!(one("$->match([1.0, 'float'], [1, 'int'])"), r#""int""#);
    assert_eq!(one("$([1.0, 2])->contains($)"), "true");
}

#[test]
fn repeated_lookups_in_a_list_agree_with_a_single_one() {
    let input = r#"{"ids": [1.0, "2", null, 3, 9007199254740993], "other": [2], "n": [1, 2, 3, null, 1, 3, 9007199254740992]}"#;
    for (mapping, output) in [
        ("$.n->map(@->in($.ids))", "[true,false,true,true,true,true,true]"),
        (
            "$.n->map([@->in($.ids), @->in($.other)])",
            "[[true,false],[false,true],[true,false],[true,false],[true,false],[true,false],[true,false]]",
        ),
    ] {
        assert_eq!(apply_to_text(mapping, input), (Some(output.to_owned()), 0), "{mapping}");
    }
}

#[test]
fn repeated_lookups_in_a_large_object_agree_with_a_single_one() {
    // the last key is there twice, and only its first value counts
    let fields: Vec<_> = (0..100).map(|i| format!(r#""k{i}": {i}"#)).collect();
    let input = format!(
        r#"{{"keys": ["k0", "k99", "none"], "byKey": {{{}, "k99": -1}}}}"#,
        fields.join(", ")
    );
    let once = "$.keys->map(@->as($key)->echo($.byKey->get($key) ?? null))";
    let expected = "[0,99,null]";
    assert_eq!(apply_to_text(once, &input).0.unwrap(), expected);
    let repeated = format!("[{}]", vec![once; 10].join(", "));
    let expected = format!("[{}]", [expected; 10].join(","));
    assert_eq!(apply_to_text(&repeated, &input).0.unwrap(), expected);
}

#[test]
fn accepted_method_calls_evaluate() {
    // a call that composes but always fails would only show up at runtime
    for (methods, input, arg) in [
        ("as", "1", "$x"),
        ("echo map", "[1]", "@"),
        ("match", "1", "[1, 2]"),
        ("first last size get slice", "[1]", "0"),
        (
            "entries keysToCamelCase keysToCamelCaseDeep",
            "{ a: 1 }",
            "0",
        ),
        ("joinNotNull", "[1]", "','"),
        ("filter find and or not", "true", "true"),
        ("eq ne gt gte lt lte add sub mul div mod toString", "2", "1"),
        ("in", "1", "[1]"),
        ("contains", "[1]", "1"),
        ("parseInt", "'1'", "10"),
        ("jsonParse jsonStringify encode decode", "'1'", "'json'"),
        ("split trim trimStart trimEnd", "'ab'", "'b'"),
        ("withError withWarning", "1", "'x'"),
    ] {
        for method in methods.split(' ') {
            for args in [
                "",
                "()",
                &format!("({arg})"),
                &format!("({arg}, {arg}, {arg})"),
            ] {
                // apollo also composes `jsonParse()` and fails it at runtime. a `match` without
                // arms matches nothing
                if args == "()" && matches!(method, "jsonParse" | "jsonStringify" | "match") {
                    continue;
                }
                let text = format!("$({input})->{method}{args}");
                let selection = Selection::parse(&text, V0_4).unwrap();
                let Expr::Path(_, steps, _) = &selection.0 else {
                    unreachable!()
                };
                let [Step::Method(method, args)] = steps.as_slice() else {
                    unreachable!()
                };
                if method.accepts(args.as_deref()) {
                    let output = selection.apply_to(&Value::Null, &variables([]), &mut 0);
                    assert!(output.unwrap().is_some(), "{text}");
                }
            }
        }
    }
}
