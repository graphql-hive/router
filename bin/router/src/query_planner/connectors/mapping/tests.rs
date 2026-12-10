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
        let (value, diagnostics) = Selection::parse(text, version)
            .unwrap()
            .apply(&input, &Variables::default());
        assert_eq!(value, Some(output), "{text}");
        assert_eq!(diagnostics.len(), problems, "{text}: {diagnostics:?}");
    }
}

#[test]
fn unknown_arrow_method_only_fails_the_evaluated_path() {
    let (value, problems) = Selection::parse("name id: data.first->id", V0_3)
        .unwrap()
        .apply(
            &json!({"name": "fern", "data": {"first": {"id": "one"}}}),
            &Variables::new(),
        );
    assert_eq!(value, Some(json!({"name": "fern"})));
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].kind, ProblemKind::Mapping);
    assert_eq!(problems[0].message, "Method ->id not found");
    assert_eq!(problems[0].input_path, ["data", "first", "->id"]);
}

#[test]
fn public_method_names() {
    use Method::*;
    for (method, name) in [
        (As, "as"),
        (Echo, "echo"),
        (Map, "map"),
        (Match, "match"),
        (First, "first"),
        (Last, "last"),
        (Slice, "slice"),
        (Size, "size"),
        (Entries, "entries"),
        (Get, "get"),
        (JoinNotNull, "joinNotNull"),
        (Filter, "filter"),
        (Find, "find"),
        (Eq, "eq"),
        (Ne, "ne"),
        (Gt, "gt"),
        (Gte, "gte"),
        (Lt, "lt"),
        (Lte, "lte"),
        (Not, "not"),
        (And, "and"),
        (Or, "or"),
        (In, "in"),
        (Contains, "contains"),
        (Add, "add"),
        (Sub, "sub"),
        (Mul, "mul"),
        (Div, "div"),
        (Mod, "mod"),
        (ToString, "toString"),
        (ParseInt, "parseInt"),
        (JsonParse, "jsonParse"),
        (JsonStringify, "jsonStringify"),
        (KeysToCamelCase, "keysToCamelCase"),
        (KeysToCamelCaseDeep, "keysToCamelCaseDeep"),
        (Split, "split"),
        (Trim, "trim"),
        (TrimStart, "trimStart"),
        (TrimEnd, "trimEnd"),
        (WithError, "withError"),
        (WithWarning, "withWarning"),
    ] {
        assert_eq!(Method::parse(name), Some(method), "{name}");
        assert_eq!(method.name(), name);
    }
}

#[test]
fn public_method_examples() {
    let input = json!({"markup": "<a>", "count": 2, "items": [{"name": "one", "ok": false}, {"name": "two", "ok": true}]});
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
        ("'Éclair'->first", json!("É")),
        ("'bread'->last", json!("d")),
        ("[1, 2, 3]->slice(1, 2)", json!([2])),
        ("[1, 2, 3]->get(-1)", json!(3)),
        ("{ a: 2 b: 3 }->entries.key", json!(["a", "b"])),
        ("'é'->size", json!(2)),
        ("[1, null, 'm']->joinNotNull('-')", json!("1-m")),
        ("true->and(true, false, @.notRead)", json!(false)),
        ("false->or(false, true, @.notRead)", json!(true)),
        ("true->not", json!(false)),
        ("{ x: 2 }->eq({x: 2})", json!(true)),
        ("2->ne('2')", json!(true)),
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
        let (actual, problems) = Selection::parse(text, V0_4).unwrap().apply(&input, &vars);
        assert!(problems.is_empty(), "{text}: {problems:?}");
        assert_eq!(actual, Some(expected), "{text}");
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
    let (output, problems) = selection.apply(&Value::Null, &vars);
    assert!(problems.is_empty(), "{problems:?}");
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
    let (value, problems) = Selection::parse(
        "out: $(null->withError({message: 'not available' extensions: {code: 'MISSING'}}) ?? label->withWarning({fallback: @}))",
        V0_4,
    ).unwrap().apply(&input, &Variables::default());
    assert_eq!(value, Some(json!({"out": "plant"})));
    assert_eq!(problems[0].kind, ProblemKind::Error);
    assert_eq!(problems[0].extensions, Some(json!({"code": "MISSING"})));
    assert_eq!(problems[1].kind, ProblemKind::Warning);
    assert_eq!(problems[1].message, r#"{"fallback":"plant"}"#);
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
        ("'é'->slice(0, 1)", None, 1),
        ("true->size", None, 1),
        ("[1]->entries", None, 1),
        ("[1]->get(5)", None, 1),
        ("[1]->joinNotNull(0)", None, 1),
        ("[1, 2]->filter(@)", None, 2),
        ("[1, 2]->find(@)", None, 1),
        ("1->eq()", None, 1),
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
        let (value, problems) = Selection::parse(text, V0_4)
            .unwrap()
            .apply(&Value::Null, &Variables::default());
        assert_eq!(value, expected, "{text}");
        assert_eq!(problems.len(), count, "{text}: {problems:?}");
    }
}

#[test]
fn templates_render_only_scalar_holes_and_escape_dynamic_urls() {
    let vars = Variables::from([(
        "args".into(),
        json!({"slug": "a/b?x=é%20", "parts": ["A", "B"], "empty": null}),
    )]);
    let template = StringTemplate::parse("/v1/{$args.slug}\n?q={$args.parts->joinNotNull(',')}&fixed=%2F&nil={$args.empty}&missing={$args.missing}", V0_4).unwrap();
    let (url, problems) = template.render(&vars, TemplateMode::Url).unwrap();
    assert_eq!(
        url,
        "/v1/a%2Fb%3Fx%3D%C3%A9%2520?q=A%2CB&fixed=%2F&nil=&missing="
    );
    assert_eq!(problems.len(), 1);
    let (value, _) = StringTemplate::parse(
        "Bearer {$args.slug # note}\t/\n{$({ value: 'ok' }).value}",
        V0_4,
    )
    .unwrap()
    .render(&vars, TemplateMode::Header)
    .unwrap();
    assert_eq!(value, "Bearer a/b?x=é%20/ok");
    assert!(StringTemplate::parse("{$({ value: '}' }).value}", V0_4).is_err());
    assert!(StringTemplate::parse("{$args.parts}", V0_4)
        .unwrap()
        .render(&vars, TemplateMode::Header)
        .is_err());
    assert!(StringTemplate::parse("{$args.parts", V0_4).is_err());
    assert!(StringTemplate::parse("x{$args.parts | 0}", V0_4).is_err());
}

#[test]
fn selection_shapes_keep_known_fields_and_alternatives() {
    use OutputShape::*;
    let id = Object([("id".into(), Unknown)].into());
    for (text, expected) in [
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
    let (output, problems) = selection.apply(&json!(null), &variables);
    assert_eq!(
        output,
        Some(
            json!({"product": 42, "user": "u", "ids": ["a", "b"], "ok": true, "client": "mobile", "rateLimit": 50, "region": "EU", "account": "sample", "enabled": true})
        )
    );
    assert!(problems.is_empty(), "{problems:?}");
    let missing = Selection::parse("$env.NOT_PROVIDED", V0_3)
        .unwrap()
        .apply(&json!(null), &variables);
    assert_eq!(missing.0, None);
    assert_eq!(missing.1.len(), 1);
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
fn projected_problem_paths() {
    let input = json!({"books": [{"title": "Intro"}, {}]});
    let vars = Variables::from([("args".into(), input.clone())]);
    for (text, expected, input_path) in [
        (
            "titles: $.books.title",
            Some(json!({"titles": ["Intro", null]})),
            vec![json!("books"), json!(1), json!("title")],
        ),
        (
            "$args.books->echo(@).title",
            Some(json!(["Intro", null])),
            vec![
                json!("$args"),
                json!("books"),
                json!("->echo"),
                json!(1),
                json!("title"),
            ],
        ),
        (
            "$.books->first { title missing: $.details?.name extra: @.extra }",
            Some(json!({"title": "Intro"})),
            vec![json!("books"), json!("->first"), json!("extra")],
        ),
        (
            "$.books->first->echo($.missing)",
            None,
            vec![json!("missing")],
        ),
    ] {
        let (value, problems) = Selection::parse(text, V0_4).unwrap().apply(&input, &vars);
        assert_eq!(value, expected, "{text}");
        assert_eq!(problems.len(), 1, "{text}: {problems:?}");
        assert_eq!(problems[0].input_path, input_path, "{text}");
        assert!(problems[0].output_path.is_empty(), "{text}");
    }
}

#[test]
fn mapping_problems_deduplicate_without_projecting_output_paths() {
    let selection = Selection::parse(
        "x: $.items->map({ c: $.currency w: @->withWarning('stale') e: @->withError('invalid') })",
        V0_4,
    )
    .unwrap();
    let (_, problems) = selection.apply(&json!({"items": [1, 2]}), &Variables::default());
    assert_eq!(problems.len(), 5, "{problems:?}");
    assert_eq!(problems[0].kind, ProblemKind::Mapping);
    assert_eq!(problems[0].input_path, vec![json!("currency")]);
    assert!(problems[0].output_path.is_empty());
    for (i, pair) in problems[1..].chunks_exact(2).enumerate() {
        assert_eq!(pair[0].kind, ProblemKind::Warning);
        assert_eq!(pair[0].output_path, vec![json!("x"), json!(i), json!("w")]);
        assert_eq!(pair[1].kind, ProblemKind::Error);
        assert_eq!(pair[1].output_path, vec![json!("x"), json!(i), json!("e")]);
    }
}
