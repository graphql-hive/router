// Runs graphql-tools' validation (with the router's rules) and ours on the same operations and
// wants the same errors: messages, locations, order. Operations come from graphql-tools' rule
// tests, the router's rule tests and e2e (validate_diff/ops.json, made by validate_diff/harvest.py),
// plus the bench and wfg operations.
//
// graphql-tools reports a few rules out of hash maps, in random order. Errors with the same
// code next to each other are compared sorted.

use graphql_tools::parser::{parse_query, parse_schema};
use graphql_tools::static_graphql::schema::Document as SchemaDoc;
use graphql_tools::validation::rules::{
    default_rules_validation_plan_with_options, DeferDirectiveLabel, DeferDirectiveOnRootField,
    ValidationOptions,
};
use graphql_tools::validation::validate::{validate, ValidationPlan};
use hive_router::pipeline::validation::fast::{MaxDepth, Options, Schema};
use hive_router::pipeline::validation::{
    defer_in_subscription_rule::DeferInSubscriptionRule, max_aliases_rule::MaxAliasesRule,
    max_defers_rule::MaxDefersRule, max_depth_rule::MaxDepthRule,
    max_directives_rule::MaxDirectivesRule,
};
use hive_router::query_planner::consumer_schema::ConsumerSchema;
use serde_json::json;
use std::path::Path;

type Err = (String, String, Vec<(usize, usize)>);

const DEFER: &str =
    "\ndirective @defer(if: Boolean! = true, label: String) on FRAGMENT_SPREAD | INLINE_FRAGMENT\n";

fn configs() -> Vec<(&'static str, Options)> {
    vec![
        ("default", Options::default()),
        (
            "router",
            Options {
                disable_int_value_range_validation: false,
                max_depth: Some(MaxDepth {
                    n: 4,
                    ignore_introspection: true,
                    flatten_fragments: false,
                }),
                max_directives: Some(2),
                defer: true,
                max_defers: Some(1),
                max_aliases: Some(2),
            },
        ),
        (
            "router-tight",
            Options {
                disable_int_value_range_validation: true,
                max_depth: Some(MaxDepth {
                    n: 2,
                    ignore_introspection: false,
                    flatten_fragments: true,
                }),
                max_directives: Some(0),
                defer: true,
                max_defers: Some(0),
                max_aliases: Some(0),
            },
        ),
    ]
}

// the plan the router builds in bin/router/src/lib.rs
fn plan(o: &Options) -> ValidationPlan {
    let mut plan = default_rules_validation_plan_with_options(ValidationOptions {
        disable_int_value_range_validation: o.disable_int_value_range_validation,
        ..Default::default()
    });
    if let Some(d) = &o.max_depth {
        let config = json!({"n": d.n, "ignore_introspection": d.ignore_introspection, "flatten_fragments": d.flatten_fragments});
        plan.add_rule(Box::new(MaxDepthRule {
            config: serde_json::from_value(config).unwrap(),
        }));
    }
    if let Some(n) = o.max_directives {
        plan.add_rule(Box::new(MaxDirectivesRule {
            config: serde_json::from_value(json!({ "n": n })).unwrap(),
        }));
    }
    if o.defer {
        plan.add_rule(Box::new(DeferDirectiveOnRootField::new()));
        plan.add_rule(Box::new(DeferInSubscriptionRule));
        plan.add_rule(Box::new(DeferDirectiveLabel::new()));
        if let Some(n) = o.max_defers {
            plan.add_rule(Box::new(MaxDefersRule {
                config: serde_json::from_value(json!({ "n": n })).unwrap(),
            }));
        }
    }
    if let Some(n) = o.max_aliases {
        plan.add_rule(Box::new(MaxAliasesRule {
            config: serde_json::from_value(json!({ "n": n })).unwrap(),
        }));
    }
    plan
}

/// sorts each run of errors that share a code
fn canon(mut errs: Vec<Err>) -> Vec<Err> {
    let mut i = 0;
    while i < errs.len() {
        let j = (i..errs.len())
            .find(|&j| errs[j].0 != errs[i].0)
            .unwrap_or(errs.len());
        errs[i..j].sort();
        i = j;
    }
    errs
}

struct Schemas {
    gt: SchemaDoc,
    fast: Schema<'static>,
}

impl Schemas {
    fn new(gt: SchemaDoc) -> Self {
        // kept for the whole test
        let text = gt.to_string().leak();
        let fast = Schema::new(&hive_router::sdl::parse(text).unwrap());
        Schemas { gt, fast }
    }
}

#[derive(Default)]
struct Report {
    checked: usize,
    with_errors: usize,
    gt_parse_failed: usize,
    only_fast_parsed: usize,
    failures: Vec<String>,
}

fn check(
    report: &mut Report,
    label: &str,
    op: &str,
    s: &Schemas,
    opts: &Options,
    plan: &ValidationPlan,
) {
    let gt_doc = match parse_query::<String>(op) {
        Ok(d) => d.into_static(),
        Err(_) => {
            report.gt_parse_failed += 1;
            if hive_router::pipeline::validation::fast::parse(op).is_ok() {
                report.only_fast_parsed += 1;
            }
            return;
        }
    };
    let doc = match hive_router::pipeline::validation::fast::parse(op) {
        Ok(d) => d,
        Err(e) => {
            report.failures.push(format!(
                "{label}: graphql-tools parses it, we don't: {e}\n{op}"
            ));
            return;
        }
    };
    // the converted doc is what graphql-tools parsed, positions included, brace spans aside
    let mut converted = hive_router::pipeline::validation::fast::to_graphql_tools(&doc);
    let mut parsed = gt_doc.clone();
    clear_spans(&mut converted);
    clear_spans(&mut parsed);
    if converted != parsed {
        report.failures.push(format!(
            "{label}: converted doc differs\n{op}\n--- graphql-tools:\n{parsed:?}\n--- converted:\n{converted:?}"
        ));
    }
    let want: Vec<Err> = validate(&s.gt, &gt_doc, plan)
        .into_iter()
        .map(|e| {
            let locs = e.locations.iter().map(|p| (p.line, p.column)).collect();
            (e.error_code.to_string(), e.message, locs)
        })
        .collect();
    let got: Vec<Err> = hive_router::pipeline::validation::fast::validate(&s.fast, &doc, opts)
        .into_iter()
        .map(|e| (e.code.to_string(), e.message, e.locations))
        .collect();
    report.checked += 1;
    report.with_errors += !want.is_empty() as usize;
    let (want, got) = (canon(want), canon(got));
    if want != got {
        report.failures.push(format!(
            "{label}\n--- op:\n{op}\n--- graphql-tools:\n{}\n--- fast:\n{}",
            want.iter()
                .map(|e| format!("  {e:?}"))
                .collect::<Vec<_>>()
                .join("\n"),
            got.iter()
                .map(|e| format!("  {e:?}"))
                .collect::<Vec<_>>()
                .join("\n"),
        ));
    }
}

fn clear_spans(doc: &mut graphql_tools::static_graphql::query::Document) {
    use graphql_tools::static_graphql::query::{
        Definition, OperationDefinition, Selection, SelectionSet,
    };
    fn set(s: &mut SelectionSet) {
        s.span = Default::default();
        for item in &mut s.items {
            match item {
                Selection::Field(f) => set(&mut f.selection_set),
                Selection::InlineFragment(f) => set(&mut f.selection_set),
                Selection::FragmentSpread(_) => {}
            }
        }
    }
    for def in &mut doc.definitions {
        match def {
            Definition::Fragment(f) => set(&mut f.selection_set),
            Definition::Operation(OperationDefinition::SelectionSet(s)) => set(s),
            Definition::Operation(OperationDefinition::Query(o)) => set(&mut o.selection_set),
            Definition::Operation(OperationDefinition::Mutation(o)) => set(&mut o.selection_set),
            Definition::Operation(OperationDefinition::Subscription(o)) => {
                set(&mut o.selection_set)
            }
        }
    }
}

fn repo(path: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn sdl(text: &str) -> SchemaDoc {
    parse_schema::<String>(text).unwrap().into_static()
}

// Hand-written: positions after tabs, `\r`, comments, a BOM, unicode and block strings, how
// values print, and the rules that carry state between nodes.
const EDGE: &[&str] = &[
    "\t\t{ dog { unknown } }",
    "# comment\r{ dog { unknown } }",
    "#c\r\n{\r\n  dog {\r\n    unknown\r\n  }\r\n}",
    "\u{feff}{ dog { unknown } }",
    "{ dog { name(surname: \"żółw 🐢\") unknown } }",
    "{ dog { name(surname: \"\"\"\n  multi\n\t line \"\"\") unknown } }",
    "{ dog { name(surname: \"\"\"one line\"\"\") unknown } }",
    "query (\"desc\" $a: Int, \"\"\"d\"\"\" $a: Int) { dog { name } }",
    "{ complicatedArgs { intArgField(intArg: 1.0) stringArgField(stringArg: 1e3) booleanArgField(booleanArg: -0.0) enumArgField(enumArg: \"BROWN\") idArgField(idArg: 1.5E-3) floatArgField(floatArg: true) } }",
    r#"{ complicatedArgs { intArgField(intArg: "a\"b\\c\u00e9\n\t\b\/") } }"#,
    "{ complicatedArgs { intArgField(intArg: {a: [1, \"x\", $v, null, B], b: {}, c: []}) } }",
    "{ dog { name } } { cat { name } } query { dog { name } } query A { dog { name } } query A { cat { name } } fragment F on Dog { name } fragment F on Dog { barks } mutation { fieldB } subscription { fieldB }",
    "{ dog(x: 1) { unknownField(y: 2) @unknownDir(z: 3) @include(if: true, w: 4) { a } name(q: 1) } }",
    "{ dog { name @unknownDir(z: 3) ... on Dog @nope(a: 1) { barks(b: 2) } } }",
    "{ complicatedArgs { intArgField(intArg: 3000000000) a: intArgField(intArg: -2147483649) b: intArgField(intArg: 2147483647) } }",
    "query Q @onField { dog @onQuery { ...F @onInlineFragment ... @onFragmentSpread { name } } } fragment F on Dog @onField { name }",
    "{ dog @onField @onField @repeatable @repeatable { name @include(if: true) @include(if: false) } }",
    "query A($a: Int, $b: String) { complicatedArgs { intArgField(intArg: $b) } } query A($c: Boolean) { dog { isHouseTrained(atOtherHomes: $c) ...F } } fragment F on Dog { doesKnowCommand(dogCommand: $d) isAtLocation(x: $a) } query B($a: [Int], $e: Int = 1, $f: Int = null) { dog { ...F isAtLocation(y: $e) } complicatedArgs { nonNullIntArgField(nonNullIntArg: $f) stringListNonNullArgField(stringListNonNullArg: [$b]) } }",
    "mutation { ... @defer { fieldB } ...M @defer } fragment M on MutationRoot { ... @defer(label: \"x\") { fieldB } } subscription S { ... @defer(if: false) { fieldB } fieldB @defer }",
    "query ($l: String) { dog { ... @defer(label: \"a\") { name } ... @defer(label: \"a\") { barks } ... @defer(label: $l) { nickname } ... @defer(label: null) { barkVolume } ... @defer(label: \"\\u0061\") { name } } }",
    "{ dog { ...A } } fragment A on Dog { mother { father { ...A } } } fragment B on Dog { mother { ...B } } fragment C on Dog { ...D } fragment D on Dog { ...C ...C }",
    "{ dog { name: nickname name } dog { mother { name } } dog { mother { name: barks } } catOrDog { ... on Dog { x: name } ... on Cat { x: meows } } pet { ... on Dog { y: name } ... on Cat { y: meows } } }",
    "{ dog { ...X ...Y } } fragment X on Dog { a: name mother { b: name } } fragment Y on Dog { a: nickname mother { b: barks } } fragment Z on Cat { ...X }",
    "{dog{name,,,unknown,},}",
    "{ dog { ... on Nope { name } ... on DogCommand { name } ...Missing } } fragment G on Int { x } fragment H on __Type { name }",
    "query ($a: Dog, $b: [Nope!]!, $c: __Foo) { dog { name } }",
    "subscription { __typename fieldB } subscription S2 { a: fieldB b: fieldB __schema { types { name } } __type(name: \"x\") { name } }",
    "{ human { pets { ... on Dog { barks } ... on Cat { meows } ... on Human { name } } relatives { ... on Pet { name } } } catOrDog { ... on Pet { name } ... on Human { name } } }",
    "{ complicatedArgs { complexArgField(complexArg: {requiredField: true, requiredField: false, unknown: 1, intField: \"x\"}) multipleReqs(req1: 1) a: complexArgField(complexArg: [1]) b: stringListArgField(stringListArg: \"x\") c: stringListArgField(stringListArg: [1, [2]]) } }",
    "{ dog { a: name a: name b: name(surname: true) b: name(surname: false) c: name(surname: $x) c: name(surname: $x) } }",
];

#[test]
fn same_errors_as_graphql_tools() {
    let fixture: serde_json::Value =
        serde_json::from_str(&repo("bin/router/tests/validate_diff/ops.json")).unwrap();
    let schemas = fixture["schemas"].as_object().unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    let supergraphs = [
        "e2e/supergraph.graphql",
        "e2e/supergraph-authz.graphql",
        "e2e/supergraph-introspection-extended.graphql",
        "e2e/supergraph-policy.graphql",
        "e2e/supergraph_demand_control.graphql",
    ];
    let mut report = Report::default();
    for (config, opts) in configs() {
        let plan = plan(&opts);
        // rule test schemas, `@defer` added when it's on and missing
        for (key, text) in schemas {
            let mut text = text.as_str().unwrap().to_string();
            if opts.defer && !text.contains("directive @defer") {
                text.push_str(DEFER);
            }
            let s = Schemas::new(sdl(&text));
            for case in cases.iter().filter(|c| c["schema"] == key.as_str()) {
                let label = format!("[{config}] {key} ({})", case["source"]);
                check(
                    &mut report,
                    &label,
                    case["op"].as_str().unwrap(),
                    &s,
                    &opts,
                    &plan,
                );
            }
        }
        let mut text = schemas["TEST_SCHEMA"].as_str().unwrap().to_string();
        if opts.defer {
            text.push_str(DEFER);
        }
        let s = Schemas::new(sdl(&text));
        for (i, op) in EDGE.iter().enumerate() {
            check(
                &mut report,
                &format!("[{config}] edge {i}"),
                op,
                &s,
                &opts,
                &plan,
            );
        }
        // e2e operations on each e2e supergraph, through the consumer schema
        for path in supergraphs {
            let text = repo(path);
            let doc = ConsumerSchema::new_from_supergraph(&sdl(&text), &text, opts.defer).document;
            let s = Schemas::new((*doc).clone());
            for case in cases.iter().filter(|c| c["schema"] == "e2e") {
                let label = format!("[{config}] {path} ({})", case["source"]);
                check(
                    &mut report,
                    &label,
                    case["op"].as_str().unwrap(),
                    &s,
                    &opts,
                    &plan,
                );
            }
        }
        // bench and wfg
        for (sg, ops) in [
            ("bench/supergraph.graphql", vec!["bench/operation.graphql"]),
            (
                "bin/router/fixture/wfg/supergraph.graphql",
                vec![
                    "bin/router/fixture/wfg/query-1.graphql",
                    "bin/router/fixture/wfg/query-2.graphql",
                    "bin/router/fixture/wfg/mutation-1.graphql",
                ],
            ),
        ] {
            let text = repo(sg);
            let doc = ConsumerSchema::new_from_supergraph(&sdl(&text), &text, opts.defer).document;
            let s = Schemas::new((*doc).clone());
            for op in ops {
                check(
                    &mut report,
                    &format!("[{config}] {op}"),
                    &repo(op),
                    &s,
                    &opts,
                    &plan,
                );
            }
        }
    }
    println!(
        "checked {} (with errors {}), graphql-tools parse failures {} (we parsed {} of them), mismatches {}",
        report.checked,
        report.with_errors,
        report.gt_parse_failed,
        report.only_fast_parsed,
        report.failures.len()
    );
    for f in report.failures.iter().take(15) {
        println!("\n==== {f}");
    }
    assert!(
        report.failures.is_empty(),
        "{} mismatches",
        report.failures.len()
    );
}
