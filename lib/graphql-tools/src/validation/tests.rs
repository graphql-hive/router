// ports of the old per-rule limit tests (aliases, defers, depth, directives, defer in subscription)
use super::{MaxDepth, Options};
use crate::sdl;

const DEFER_DEF: &str =
    "directive @defer(if: Boolean! = true, label: String) on FRAGMENT_SPREAD | INLINE_FRAGMENT\n";

/// runs the whole validator, keeps only the messages of one code
fn run(sdl_text: &str, query: &str, opts: &Options, code: &str) -> Vec<String> {
    let sdl_text = format!("{DEFER_DEF}{sdl_text}");
    let ast = sdl::parse(&sdl_text).unwrap();
    let schema = super::Schema::new(&ast);
    let doc = super::parse(query).unwrap();
    super::validate(&schema, &doc, opts)
        .into_iter()
        .filter(|e| e.code == code)
        .map(|e| e.message)
        .collect()
}

// aliases

const BOOKS: &str = r#"
    type Book {
        title: String
        author: String
    }

    type Query {
        books: [Book]
        getBook(title: String): Book
    }
"#;

fn aliases(n: usize, query: &str) -> Vec<String> {
    let opts = Options {
        max_aliases: Some(n),
        ..Default::default()
    };
    run(BOOKS, query, &opts, "MAX_ALIASES_EXCEEDED")
}

const ALIASES_QUERY: &str = r#"
    query {
        firstBooks: getBook(title: "null") {
            author
            title
        }
        secondBooks: getBook(title: "null") {
            author
            title
        }
    }
"#;

#[test]
fn aliases_should_work_by_default() {
    assert!(aliases(15, ALIASES_QUERY).is_empty());
}

#[test]
fn rejects_query_exceeding_max_aliases() {
    assert_eq!(aliases(1, ALIASES_QUERY).len(), 1);
}

#[test]
fn respects_fragment_aliases() {
    let query = r#"
        query A {
            getBook(title: "null") {
                firstTitle: title
                ...BookFragment
            }
        }
        fragment BookFragment on Book {
            secondTitle: title
        }
    "#;
    assert_eq!(aliases(1, query).len(), 1);
}

#[test]
fn aliases_do_not_crash_on_recursive_fragment() {
    let query = r#"
        query {
            ...A
        }

        fragment A on Query {
            ...B
        }

        fragment B on Query {
            ...A
        }
    "#;
    assert!(aliases(10, query).is_empty());
}

// defers

fn defers(n: usize, query: &str) -> Vec<String> {
    let opts = Options {
        defer: true,
        max_defers: Some(n),
        ..Default::default()
    };
    run(
        "type Query { me: User } type User { a: Int b: Int c: Int }",
        query,
        &opts,
        "MAX_DEFERS_EXCEEDED",
    )
}

#[test]
fn counts_every_defer_with_or_without_if() {
    let query = "query ($a: Boolean!) { me { ... @defer { a } ... @defer(if: $a) { b } ...F } } fragment F on User { ... @defer(if: false) { c } }";
    assert!(defers(3, query).is_empty());
    assert_eq!(defers(2, query), vec!["Defer limit exceeded."]);
}

#[test]
fn other_directives_dont_count() {
    let query = "query ($a: Boolean!) { me { a @include(if: $a) ... @skip(if: $a) { b } ... @defer { c } } }";
    assert!(defers(1, query).is_empty());
}

#[test]
fn a_fragment_counts_for_every_spread() {
    // one `@defer` in the text, three once `F` is inlined, nine through `G`
    let query = "{ me { ...F ...F ...F } } fragment F on User { ... @defer { a } }";
    assert!(defers(3, query).is_empty());
    assert_eq!(defers(2, query), vec!["Defer limit exceeded."]);
    let nested = "{ me { ...G ...G ...G } } fragment G on User { ...F ...F ...F } fragment F on User { ... @defer { a } }";
    assert!(defers(9, nested).is_empty());
    assert_eq!(defers(8, nested), vec!["Defer limit exceeded."]);
}

#[test]
fn each_operation_counts_on_its_own() {
    let query = "query A { me { ... @defer { a } ... @defer { b } } } query B { me { ... @defer { c } ... @defer { a } } }";
    assert!(defers(2, query).is_empty());
    assert_eq!(defers(1, query).len(), 2);
}

#[test]
fn a_defer_on_a_spread_counts_too() {
    let query = "{ me { ...F @defer } } fragment F on User { ... @defer { a } }";
    assert!(defers(2, query).is_empty());
    assert_eq!(defers(1, query), vec!["Defer limit exceeded."]);
}

#[test]
fn a_conditional_defer_counts_what_is_inside_it_twice() {
    // planned deferred and not, the nested `@defer` is in both: 1 + 2 * 1
    let query = "query ($v: Boolean!) { me { ... @defer(if: $v) { a ... @defer { b } } } }";
    assert!(defers(3, query).is_empty());
    assert_eq!(defers(2, query), vec!["Defer limit exceeded."]);
    // nested ones double each level: 1 + 2 * (1 + 2 * 1)
    let nested = "query ($v: Boolean!) { me { ... @defer(if: $v) { ... @defer(if: $v) { ... @defer(if: $v) { a } } } } }";
    assert!(defers(7, nested).is_empty());
    assert_eq!(defers(6, nested), vec!["Defer limit exceeded."]);
    // through a spread too, and a literal `if` isn't planned twice
    let spread = "query ($v: Boolean!) { me { ...F @defer(if: $v) ... @defer(if: true) { ... @defer { c } } } } fragment F on User { ... @defer { a } }";
    assert!(defers(5, spread).is_empty());
    assert_eq!(defers(4, spread), vec!["Defer limit exceeded."]);
}

// depth

const DEPTH_TYPES: &str = r#"
    type Author {
        name: String
        books: [Book]
    }

    type Book {
        title: String
        author: Author
    }

    type Query {
        books: [Book]
    }
"#;

const DEPTH_QUERY: &str = r#"
    query {
        books {
            author {
                name
            }
            title
        }
    }
"#;

const INTROSPECTION_QUERY: &str = include_str!("test_fixtures/introspection_query.fixture.graphql");

fn depth(n: usize, flatten_fragments: bool, query: &str) -> Vec<String> {
    let opts = Options {
        max_depth: Some(MaxDepth {
            n,
            ignore_introspection: true,
            flatten_fragments,
        }),
        ..Default::default()
    };
    run(DEPTH_TYPES, query, &opts, "MAX_DEPTH_EXCEEDED")
}

const DEPTH_MSG: &str = "Query depth limit exceeded.";

#[test]
fn depth_works() {
    assert!(depth(3, false, DEPTH_QUERY).is_empty());
}

fn spread_chain(n: usize) -> String {
    let mut q = String::from("{ ...F0 }");
    for i in 0..n {
        q += &format!(" fragment F{i} on Query {{ ...F{} }}", i + 1);
    }
    q + &format!(" fragment F{n} on Query {{ books {{ title }} }}")
}

/// A long chain of fragments is too deep even with no depth limit set: the walks after
/// validation would run out of stack
#[test]
fn a_long_fragment_chain_is_too_deep_without_a_limit() {
    let none = Options::default();
    assert!(run(DEPTH_TYPES, &spread_chain(100), &none, "MAX_DEPTH_EXCEEDED").is_empty());
    assert_eq!(
        run(
            DEPTH_TYPES,
            &spread_chain(100_000),
            &none,
            "MAX_DEPTH_EXCEEDED"
        ),
        [DEPTH_MSG]
    );
}

/// What the router checks when a plugin stands in for validation
#[test]
fn walkable_finds_cycles_and_long_chains() {
    use super::{walkable, Unwalkable};
    let (short, long) = (spread_chain(100), spread_chain(100_000));
    let doc = super::parse(&short).unwrap();
    assert_eq!(walkable(&doc), Ok(()));
    let doc = super::parse(&long).unwrap();
    assert_eq!(walkable(&doc), Err(Unwalkable::TooDeep));
    let doc =
        super::parse("{ ...A } fragment A on Query { ...B } fragment B on Query { ...A }").unwrap();
    assert_eq!(walkable(&doc), Err(Unwalkable::Cycle));
}

#[test]
fn rejects_query_exceeding_max_depth() {
    assert_eq!(depth(1, false, DEPTH_QUERY)[0], DEPTH_MSG);
}

const BOOKS_FRAGMENT_QUERY: &str = r#"
    query {
        ...BooksFragment
    }

    fragment BooksFragment on Query {
        books {
            title
            author {
                name
            }
        }
    }
"#;

#[test]
fn rejects_fragment_exceeding_max_depth() {
    assert_eq!(depth(4, false, BOOKS_FRAGMENT_QUERY)[0], DEPTH_MSG);
}

#[test]
fn rejects_flattened_fragment_exceeding_max_depth() {
    assert_eq!(depth(2, true, BOOKS_FRAGMENT_QUERY)[0], DEPTH_MSG);
}

#[test]
fn rejects_flattened_inline_fragment_exceeding_max_depth() {
    let query = r#"
        query {
            ... on Query {
                books {
                    title
                    author {
                        name
                    }
                }
            }
        }
    "#;
    assert_eq!(depth(2, true, query)[0], DEPTH_MSG);
}

#[test]
fn allows_introspection_queries_when_ignored() {
    assert!(depth(2, false, INTROSPECTION_QUERY).is_empty());
}

#[test]
fn rejects_recursive_fragment_exceeding_max_depth() {
    let query = r#"
        query {
            ...A
        }

        fragment A on Query {
            ...B
        }

        fragment B on Query {
            ...A
        }
    "#;
    assert_eq!(depth(3, false, query)[0], DEPTH_MSG);
}

#[test]
fn rejects_with_a_generic_message_when_expose_limits_is_false() {
    // expose_limits is not part of the validator, so the message is always the generic one
    assert_eq!(depth(2, false, DEPTH_QUERY)[0], DEPTH_MSG);
}

#[test]
fn rejects_for_fragment_named_schema_exceeding_max_depth() {
    let query = r#"
        query {
            books {
                author {
                    books {
                        author {
                            ...__schema
                        }
                    }
                }
            }
        }
        fragment __schema on Author {
            books {
                title
            }
        }
    "#;
    assert_eq!(depth(6, false, query)[0], DEPTH_MSG);
}

#[test]
fn rejects_for_exceeding_max_depth_by_reusing_a_cached_fragment() {
    let query = r#"
        query {
            books {
                author {
                    ...Test
                }
            }
            books {
                author {
                    books {
                        author {
                            ...Test
                        }
                    }
                }
            }
        }
        fragment Test on Author {
            books {
                title
            }
        }
    "#;
    assert_eq!(depth(6, false, query)[0], DEPTH_MSG);
}

#[test]
fn skips_unknown_fragment() {
    // unknown fragments are another rule's job, the depth check just skips them
    let query = r#"
        query {
            ...UnknownFragment
        }
    "#;
    assert!(depth(2, false, query).is_empty());
}

// directives

fn directives(n: usize, query: &str) -> Vec<String> {
    let opts = Options {
        max_directives: Some(n),
        ..Default::default()
    };
    run(BOOKS, query, &opts, "MAX_DIRECTIVES_EXCEEDED")
}

const DIRECTIVES_QUERY: &str = r#"
    query {
        __typename @a @a @a @a
    }
"#;

#[test]
fn directives_work() {
    assert!(directives(5, DIRECTIVES_QUERY).is_empty());
}

#[test]
fn rejects_query_exceeding_max_directives() {
    let errors = directives(3, DIRECTIVES_QUERY);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0], "Directives limit exceeded.");
}

#[test]
fn works_on_fragment() {
    let query = r#"
        query {
            ...DirectivesFragment
        }

        fragment DirectivesFragment on Query {
            __typename @a @a @a @a
        }
    "#;
    let errors = directives(3, query);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0], "Directives limit exceeded.");
}

#[test]
fn not_crash_on_recursive_fragment() {
    let query = r#"
        query {
            ...A
        }

        fragment A on Query {
            ...B
        }

        fragment B on Query {
            ...A
        }
    "#;
    assert!(directives(5, query).is_empty());
}

#[test]
fn count_directives_on_recursive_fragment_spreads() {
    let query = r#"
        query {
            ...A
        }
        fragment A on Query {
            ...B @directive1 @directive2
        }
        fragment B on Query {
            ...A @directive3 @directive4
        }
    "#;
    let errors = directives(1, query);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0], "Directives limit exceeded.");
}

// defer in subscription

fn sub_errors(query: &str) -> usize {
    let opts = Options {
        defer: true,
        ..Default::default()
    };
    run(
        "type Query { me: User } type Subscription { onUser: User } type User { a: Int b: Int }",
        query,
        &opts,
        "DEFER_IN_SUBSCRIPTION",
    )
    .len()
}

#[test]
fn rejects_any_defer_in_a_subscription() {
    assert_eq!(
        sub_errors("subscription { onUser { ... @defer { a } } }"),
        1
    );
    // with a variable `if`, or skipped, it's still rejected
    assert_eq!(
        sub_errors("subscription ($d: Boolean!) { onUser { ... @defer(if: $d) { a } ... @include(if: $d) @defer(if: $d) { b } } }"),
        2
    );
}

#[test]
fn a_literal_false_never_defers() {
    // like in a fragment shared with queries
    let query =
        "subscription { onUser { ...F } } fragment F on User { ... @defer(if: false) { a } }";
    assert_eq!(sub_errors(query), 0);
}

#[test]
fn leaves_the_root_type_to_the_root_field_rule() {
    // that one reports it, once is enough
    assert_eq!(
        sub_errors("subscription { ... @defer { onUser { a } } }"),
        0
    );
    assert_eq!(
        sub_errors(
            "subscription { ...R } fragment R on Subscription { ... @defer { onUser { a } } }"
        ),
        0
    );
    // past a field it's this rule's
    assert_eq!(
        sub_errors("subscription { ... { onUser { ... @defer { a } } } }"),
        1
    );
}

#[test]
fn rejects_a_defer_in_a_fragment_once() {
    let query = "subscription { onUser { ...F } other: onUser { ...F } } fragment F on User { ... @defer { a } }";
    assert_eq!(sub_errors(query), 1);
}

#[test]
fn leaves_queries_alone() {
    let query = "query { me { ...F } } subscription { onUser { a } } fragment F on User { ... @defer { a } }";
    assert_eq!(sub_errors(query), 0);
}

// a cycle two fields down is a cycle too, the planner would never get out of it
#[test]
fn finds_a_fragment_cycle_under_nested_fields() {
    let sdl = "type Query { book: Book } type Book { title: String related: Book }";
    let query = "{ book { ...B } } fragment B on Book { related { related { ...B } } }";
    let errors = run(sdl, query, &Options::default(), "NoFragmentsCycle");
    assert_eq!(errors, ["Cannot spread fragment \"B\" within itself."]);
}

// overlapping fields

#[test]
fn conflict_after_a_fragment_seen_already() {
    let sdl_text = "type User { id: ID name: String }\ntype Query { me: User }\n";
    let query = r#"
        { me { x: id ...A } }
        fragment A on User { ...B ...C }
        fragment B on User { y: id }
        fragment C on User { ...B ...D }
        fragment D on User { x: name }
    "#;
    let errors = run(
        sdl_text,
        query,
        &Options::default(),
        "OverlappingFieldsCanBeMerged",
    );
    assert_eq!(errors.len(), 1, "{errors:?}");
}

#[test]
fn subscription_root_without_skip_or_include() {
    let sdl_text = "type Query { a: String }\ntype Subscription { s: String t: String }\n";
    let code = "SingleFieldSubscriptions";
    let opts = Options::default();
    let errs = |q: &str| run(sdl_text, q, &opts, code);
    assert!(errs("subscription { s }").is_empty());
    assert_eq!(
        errs("subscription($v: Boolean!) { s @include(if: $v) }").len(),
        1
    );
    assert_eq!(
        errs("subscription S($v: Boolean!) { ... @skip(if: $v) { s } }").len(),
        1
    );
    assert_eq!(
        errs("subscription { ...F } fragment F on Subscription { s @skip(if: true) }").len(),
        1
    );
}

#[test]
fn unknown_dunder_field_is_unknown() {
    let sdl_text = "type Query { a: A }\ntype A { b: String }\n";
    let errs = |q: &str| run(sdl_text, q, &Options::default(), "FieldsOnCorrectType");
    assert_eq!(errs("{ a { b } __bar }").len(), 1);
    assert_eq!(errs("{ a { __schema } }").len(), 1);
    assert!(errs("{ __typename a { __typename b } __schema { queryType { name } } __type(name: \"A\") { name } }").is_empty());
}

// past 16 variables the names go in a map: same errors as with few
#[test]
fn many_variables_same_errors() {
    let sdl_text = "scalar Int\ntype Query { a(x: [Int]): Int }\n";
    let defs: Vec<String> = (0..30).map(|i| format!("$v{i}: Int")).collect();
    let uses: Vec<String> = (1..30).map(|i| format!("$v{i}")).collect();
    let q = format!(
        "query({}, $v3: Int) {{ a(x: [{}, $nope]) }}",
        defs.join(","),
        uses.join(",")
    );
    let errs = |code| run(sdl_text, &q, &Options::default(), code);
    assert_eq!(
        errs("NoUnusedVariables"),
        ["Variable \"$v0\" is never used."]
    );
    assert_eq!(
        errs("NoUndefinedVariables"),
        ["Variable \"$nope\" is not defined."]
    );
    assert_eq!(
        errs("UniqueVariableNames"),
        ["There can only be one variable named \"$v3\"."]
    );
}

// a nested conflict points at both fields, not the first one twice
#[test]
fn nested_conflict_points_at_both_fields() {
    let sdl_text = "type Query { a: T b: T } type T { x: Int y: Int }";
    let ast = sdl::parse(sdl_text).unwrap();
    let schema = super::Schema::new(&ast);
    let doc = super::parse("{\n  f: a { v: x }\n  f: a { v: y }\n}").unwrap();
    let errors = super::validate(&schema, &doc, &Options::default());
    let locs: Vec<_> = errors
        .into_iter()
        .filter(|e| e.code == "OverlappingFieldsCanBeMerged")
        .map(|e| e.locations)
        .collect();
    assert_eq!(locs, vec![vec![(2, 3), (2, 10), (3, 3), (2, 10)]]);
}

// a location listed twice counts once
#[test]
fn repeated_directive_location_still_allows_it() {
    let errors = run(
        "directive @d on FIELD | FIELD type Query { a: Int }",
        "{ a @d }",
        &Options::default(),
        "KnownDirectives",
    );
    assert!(errors.is_empty(), "{errors:?}");
}

// thousands of operations, fragments and variables: every lookup by name stays cheap, so 8x
// the document takes nowhere near 64x the time (it did when each lookup scanned a list)
#[test]
fn many_operations_and_fragments_take_linear_time() {
    let ast = sdl::parse("scalar Int type Query { a(x: Int): Int }").unwrap();
    let schema = super::Schema::new(&ast);
    let time = |n: usize| {
        let text: String = (0..n)
            .map(|i| {
                format!("query q{i}($x: Int) {{ ...f{i} }} fragment f{i} on Query {{ a(x: $x) }}\n")
            })
            .collect();
        let doc = super::parse(&text).unwrap();
        (0..3)
            .map(|_| {
                let start = std::time::Instant::now();
                let errors = super::validate(&schema, &doc, &Options::default());
                assert!(errors.is_empty(), "{:?}", &errors[..1]);
                start.elapsed()
            })
            .min()
            .unwrap()
    };
    let small = time(1_000);
    let large = time(8_000);
    assert!(
        large < small * 32,
        "8x the operations took {large:?} vs {small:?}"
    );
}

// thousands of fragments nothing spreads: each is reported once without looking through the
// ones reported before it, so 16x the document takes nowhere near 256x the time
#[test]
fn many_unused_fragments_take_linear_time() {
    let ast = sdl::parse("type Query { ping: Int }").unwrap();
    let schema = super::Schema::new(&ast);
    let time = |n: usize| {
        let mut text = String::from("{ ping }\n");
        for i in 0..n {
            text.push_str(&format!("fragment F{i} on Query {{ ping }}\n"));
        }
        let doc = super::parse(&text).unwrap();
        (0..3)
            .map(|_| {
                let start = std::time::Instant::now();
                let errors = super::validate(&schema, &doc, &Options::default());
                assert_eq!(errors.len(), n);
                start.elapsed()
            })
            .min()
            .unwrap()
    };
    let small = time(1_000);
    let large = time(16_000);
    assert!(
        large < small * 64,
        "16x the fragments took {large:?} vs {small:?}"
    );
}

#[test]
fn single_field_subscription_messages() {
    let sdl_text = "type Query { a: String }\ntype Subscription { s: String t: String }\n";
    let errs = |q: &str| run(sdl_text, q, &Options::default(), "SingleFieldSubscriptions");
    assert_eq!(
        errs("subscription S($v: Boolean!) { s @include(if: $v) t __typename }"),
        [
            "Subscription \"S\" must not use `@skip` or `@include` directives in the top level selection.",
            "Subscription \"S\" must select only one top level field.",
            "Subscription \"S\" must not select an introspection top level field.",
        ]
    );
    assert_eq!(
        errs("subscription($v: Boolean!) { s @skip(if: $v) __typename }"),
        [
            "Anonymous Subscription must not use `@skip` or `@include` directives in the top level selection.",
            "Anonymous Subscription must select only one top level field.",
            "Anonymous Subscription must not select an introspection top level field.",
        ]
    );
}

#[test]
fn missing_required_arguments_name_the_field_or_directive() {
    let sdl_text =
        "directive @d(x: Int!, y: Int = 1) on FIELD\ntype Query { a(x: Int!, y: String!): Int }\n";
    let errs = |q: &str| {
        run(
            sdl_text,
            q,
            &Options::default(),
            "ProvidedRequiredArguments",
        )
    };
    assert_eq!(
        errs("{ a(y: \"s\") @d(y: 2) }"),
        [
            "Field \"a\" argument \"x\" of type \"Int!\" is required, but it was not provided.",
            "Directive \"@d\" argument \"x\" of type \"Int!\" is required, but it was not provided.",
        ]
    );
}

// past 16 names the checks use a map: same errors, in the order first seen
#[test]
fn repeated_argument_and_input_field_names() {
    let sdl_text = "input I { a: Int b: Int }\ntype Query { f(a: Int, b: Int, i: I): Int }\n";
    let errs = |q: &str, code| run(sdl_text, q, &Options::default(), code);
    assert_eq!(
        errs("{ f(b: 1, a: 1, b: 2, a: 3, b: 4) }", "UniqueArgumentNames"),
        [
            "There can be only one argument named \"b\".",
            "There can be only one argument named \"a\".",
        ]
    );
    let many: String = (0..20).map(|i| format!("x{i}: 1, ")).collect();
    assert_eq!(
        errs(
            &format!("{{ f({many}b: 1, x3: 2, b: 2) }}"),
            "UniqueArgumentNames"
        ),
        [
            "There can be only one argument named \"x3\".",
            "There can be only one argument named \"b\".",
        ]
    );
    assert_eq!(
        errs(
            "{ f(i: { b: 1, a: 1, b: 2, b: 3 }) }",
            "UniqueInputFieldNames"
        ),
        [
            "There can be only one input field named \"b\".",
            "There can be only one input field named \"b\".",
        ]
    );
    assert_eq!(
        errs(
            &format!("{{ f(i: {{ {many}a: 1, x3: 2 }}) }}"),
            "UniqueInputFieldNames"
        ),
        ["There can be only one input field named \"x3\"."]
    );
}
