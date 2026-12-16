// local: graphql-tools' parse errors next to the router's parser's, for a list of texts
fn main() {
    let texts = [
        "{ i bad query",
        "",
        "   ",
        "{",
        "}",
        "query",
        "query Q",
        "query Q(",
        "query Q($a)",
        "query Q($a: )",
        "{ a(x: ) }",
        "{ a(x: 1 }",
        "{ a(: 1) }",
        "{ ...  }",
        "{ ... on }",
        "fragment F { a }",
        "fragment on on T { a }",
        "{ a @ }",
        "{ a @skip( }",
        "{ a: }",
        "{ a(x: \"unterminated) }",
        "{ a(x: \"\"\"open) }",
        "{ a(x: 1.) }",
        "{ a(x: 01) }",
        "{ a(x: [1, 2) }",
        "{ a(x: {b: 1) }",
        "{ a } }",
        "{ a } extra",
        "mutation { a } subscription",
        "{ a(x: $) }",
        "{ a . b }",
        "{ a\n  b(\n }",
        "{ \u{e9}t\u{e9} }",
        "{ a(x: \"\\q\") }",
        "type Query { a: Int }",
        "{ a(x: -) }",
        "{ a(x: 1e) }",
    ];
    for t in texts {
        let gt = match graphql_tools::parser::parse_query::<String>(t) {
            Ok(_) => "OK".to_string(),
            Err(e) => format!("{e}"),
        };
        let ours = match hive_router::query_planner::planner::doc::parse(t) {
            Ok(_) => "OK".to_string(),
            Err(e) => format!("{e}"),
        };
        println!("=== {t:?}\n--- graphql-tools\n{gt}\n--- ours\n{ours}\n");
    }
}
