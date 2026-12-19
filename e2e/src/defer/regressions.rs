//! Deferred fragments that need data from somewhere else first: a `@requires` from a third
//! subgraph, a context value from an ancestor, a key under lists, a compound key with a null in
//! it. Each test checks the parts against the same query without `@defer`, unless an error
//! makes the two differ on purpose.

use insta::assert_snapshot;
use serde_json::{json, Value};

use super::*;

fn path(name: &str) -> String {
    format!("src/defer/regressions/{name}.graphql")
}

// a deferred `@requires` whose required field comes from a third subgraph

fn requires_third_mocks() -> Value {
    json!({
        "g_d39d5844fe327901": {
            "query": {
                "f_6fd2d027566477e8(a_2ea90ee636339de5: \"s_f1a50dbba88d292f\")": { "__typename": "T_0a7d72663b6a2897", "f_61470ae6d2052e69": "1", "f_8d0d36016ebd1501": "n1" },
                "f_6fd2d027566477e8(a_2ea90ee636339de5: \"s_5d3256d72505206d\")": { "__typename": "T_0a7d72663b6a2897", "f_61470ae6d2052e69": "2", "f_8d0d36016ebd1501": "n2" }
            }
        },
        "g_b193b8d539b1f6bd": {
            "entities": [
                { "__typename": "T_0a7d72663b6a2897", "f_61470ae6d2052e69": "1", "f_547cee5b98c1087f": "k-1" },
                { "__typename": "T_0a7d72663b6a2897", "f_61470ae6d2052e69": "2", "f_547cee5b98c1087f": "k-2" }
            ]
        },
        "g_1bcf0bb0c5625ed7": {
            "entities": [{
                "__typename": "T_0a7d72663b6a2897",
                "f_61470ae6d2052e69": "1",
                "f_547cee5b98c1087f": "k-1",
                "f_76e649c246dd14ce": ["r-k-1"],
                "f_acd4246db2c072de": "t-k-1"
            }]
        }
    })
}

#[ntex::test]
/// The key comes first, then the required field, then the deferred field.
async fn deferred_requires_from_a_third_subgraph() {
    let setup = start_full(&path("requires-third"), mocks(requires_third_mocks()), "").await;
    let run = setup
        .check(r#"{ f_6fd2d027566477e8(a_2ea90ee636339de5: "s_f1a50dbba88d292f") { f_8d0d36016ebd1501 ... @defer { f_76e649c246dd14ce } } }"#, None)
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_6fd2d027566477e8":{"f_8d0d36016ebd1501":"n1"}},"pending":[{"id":"0","path":["f_6fd2d027566477e8"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_76e649c246dd14ce":["r-k-1"]}}],"completed":[{"id":"0"}]}
    g_1bcf0bb0c5625ed7: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_76e649c246dd14ce}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1","f_547cee5b98c1087f":"k-1"}]}
    g_b193b8d539b1f6bd: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_547cee5b98c1087f}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1"}]}
    g_d39d5844fe327901: query($_v0:ID!){f_6fd2d027566477e8(a_2ea90ee636339de5:$_v0){f_8d0d36016ebd1501 __typename f_61470ae6d2052e69}} {"_v0":"s_f1a50dbba88d292f"}
    "#);
}

#[ntex::test]
/// An aliased sibling of the same field comes first and must not take the requirement.
async fn deferred_requires_after_an_aliased_sibling() {
    let setup = start_full(&path("requires-third"), mocks(requires_third_mocks()), "").await;
    let run = setup
        .check(
            r#"{ f_8eb68dc21ba82dad: f_6fd2d027566477e8(a_2ea90ee636339de5: "s_5d3256d72505206d") { f_61470ae6d2052e69 } f_6fd2d027566477e8(a_2ea90ee636339de5: "s_f1a50dbba88d292f") { f_8d0d36016ebd1501 ... @defer { f_76e649c246dd14ce } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_8eb68dc21ba82dad":{"f_61470ae6d2052e69":"2"},"f_6fd2d027566477e8":{"f_8d0d36016ebd1501":"n1"}},"pending":[{"id":"0","path":["f_6fd2d027566477e8"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_76e649c246dd14ce":["r-k-1"]}}],"completed":[{"id":"0"}]}
    g_1bcf0bb0c5625ed7: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_76e649c246dd14ce}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1","f_547cee5b98c1087f":"k-1"}]}
    g_b193b8d539b1f6bd: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_547cee5b98c1087f}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1"}]}
    g_d39d5844fe327901: query($_v0:ID!,$_v1:ID!){f_8eb68dc21ba82dad:f_6fd2d027566477e8(a_2ea90ee636339de5:$_v0){f_61470ae6d2052e69} f_6fd2d027566477e8(a_2ea90ee636339de5:$_v1){f_8d0d36016ebd1501 __typename f_61470ae6d2052e69}} {"_v0":"s_5d3256d72505206d","_v1":"s_f1a50dbba88d292f"}
    "#);
}

#[ntex::test]
/// The inner and outer fragments need the same field, it's fetched once.
async fn nested_defers_share_a_requirement() {
    let setup = start_full(&path("requires-third"), mocks(requires_third_mocks()), "").await;
    let run = setup
        .check(
            r#"{ f_6fd2d027566477e8(a_2ea90ee636339de5: "s_f1a50dbba88d292f") { f_8d0d36016ebd1501 ... @defer(label: "s_12f469d04e22e7f8") { f_76e649c246dd14ce ... @defer(label: "s_64385f9767674931") { f_acd4246db2c072de } } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_6fd2d027566477e8":{"f_8d0d36016ebd1501":"n1"}},"pending":[{"id":"0","path":["f_6fd2d027566477e8"],"label":"s_12f469d04e22e7f8"}],"hasNext":true}
    {"pending":[{"id":"1","path":["f_6fd2d027566477e8"],"label":"s_64385f9767674931"}],"incremental":[{"id":"0","data":{"f_76e649c246dd14ce":["r-k-1"]}}],"completed":[{"id":"0"}]}
    {"incremental":[{"id":"1","data":{"f_acd4246db2c072de":"t-k-1"}}],"completed":[{"id":"1"}]}
    g_1bcf0bb0c5625ed7: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_76e649c246dd14ce}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1","f_547cee5b98c1087f":"k-1"}]}
    g_1bcf0bb0c5625ed7: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_acd4246db2c072de}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1","f_547cee5b98c1087f":"k-1"}]}
    g_b193b8d539b1f6bd: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_547cee5b98c1087f}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1"}]}
    g_d39d5844fe327901: query($_v0:ID!){f_6fd2d027566477e8(a_2ea90ee636339de5:$_v0){f_8d0d36016ebd1501 __typename f_61470ae6d2052e69}} {"_v0":"s_f1a50dbba88d292f"}
    "#);
}

// deferred fields that read a context value from the root

fn context_root_mocks(value: Value) -> Value {
    // the context value reaches the field as an argument
    let shown = value.as_str().unwrap_or("null");
    let mut entity = json!({ "__typename": "T_0a7d72663b6a2897", "f_61470ae6d2052e69": "1", "f_547cee5b98c1087f": "k-1", "f_76e649c246dd14ce": ["1/k-1"] });
    entity[format!("f_3dbd387aebd8c971(a_0d895dbe7b230973: {value})")] =
        json!(format!("1/k-1/{shown}"));
    entity[format!("f_da9711ba1abe2387(a_0d895dbe7b230973: {value})")] =
        json!(format!("r-{shown}-1"));
    json!({
        "g_b23f0141d00dbffa": {
            "query": {
                "f_6fd2d027566477e8(a_2ea90ee636339de5: \"s_f1a50dbba88d292f\")": { "__typename": "T_0a7d72663b6a2897", "f_61470ae6d2052e69": "1", "f_8d0d36016ebd1501": "n-1" },
                "f_6fd2d027566477e8(a_2ea90ee636339de5: \"s_5d3256d72505206d\")": { "__typename": "T_0a7d72663b6a2897", "f_61470ae6d2052e69": "2", "f_8d0d36016ebd1501": "n-2" }
            }
        },
        "g_9d4965f4226c3ca6": { "query": { "f_f61b567d779d3605": "Market" } },
        "g_bece96478adf6ed1": { "query": { "f_74b0dd4dee2a6d52": value }, "entities": [entity] },
        "g_870105d95b93503e": {
            "entities": [
                { "__typename": "T_0a7d72663b6a2897", "f_61470ae6d2052e69": "1", "f_547cee5b98c1087f": "k-1" },
                { "__typename": "T_0a7d72663b6a2897", "f_61470ae6d2052e69": "2", "f_547cee5b98c1087f": "k-2" }
            ]
        }
    })
}

#[ntex::test]
/// The client also selects the context field.
async fn deferred_context_from_the_root() {
    let setup = start_full(
        &path("context-root"),
        mocks(context_root_mocks(json!("EUR"))),
        "",
    )
    .await;
    let run = setup
        .check(
            r#"{ f_74b0dd4dee2a6d52 f_6fd2d027566477e8(a_2ea90ee636339de5: "s_f1a50dbba88d292f") { f_8d0d36016ebd1501 ... @defer { f_da9711ba1abe2387 } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_74b0dd4dee2a6d52":"EUR","f_6fd2d027566477e8":{"f_8d0d36016ebd1501":"n-1"}},"pending":[{"id":"0","path":["f_6fd2d027566477e8"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_da9711ba1abe2387":"r-EUR-1"}}],"completed":[{"id":"0"}]}
    g_b23f0141d00dbffa: query($_v0:ID!){f_6fd2d027566477e8(a_2ea90ee636339de5:$_v0){f_8d0d36016ebd1501 __typename f_61470ae6d2052e69}} {"_v0":"s_f1a50dbba88d292f"}
    g_bece96478adf6ed1: query($representations:[_Any!]!,$__context_0:String){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_da9711ba1abe2387(a_0d895dbe7b230973:$__context_0)}}} {"__context_0":"EUR","representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1"}]}
    g_bece96478adf6ed1: {f_74b0dd4dee2a6d52}
    "#);
}

#[ntex::test]
/// The inner fragment needs the context and the outer fragment's requirement.
async fn nested_defer_keeps_the_ancestor_context() {
    let setup = start_full(
        &path("context-root"),
        mocks(context_root_mocks(json!("EUR"))),
        "",
    )
    .await;
    let run = setup
        .check(
            r#"{ f_6fd2d027566477e8(a_2ea90ee636339de5: "s_f1a50dbba88d292f") { f_8d0d36016ebd1501 ... @defer(label: "s_12f469d04e22e7f8") { f_76e649c246dd14ce ... @defer(label: "s_64385f9767674931") { f_b0054dd2991dd5b1: f_3dbd387aebd8c971 } } } f_f61b567d779d3605 }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_6fd2d027566477e8":{"f_8d0d36016ebd1501":"n-1"},"f_f61b567d779d3605":"Market"},"pending":[{"id":"0","path":["f_6fd2d027566477e8"],"label":"s_12f469d04e22e7f8"}],"hasNext":true}
    {"pending":[{"id":"1","path":["f_6fd2d027566477e8"],"label":"s_64385f9767674931"}],"incremental":[{"id":"0","data":{"f_76e649c246dd14ce":["1/k-1"]}}],"completed":[{"id":"0"}]}
    {"incremental":[{"id":"1","data":{"f_b0054dd2991dd5b1":"1/k-1/EUR"}}],"completed":[{"id":"1"}]}
    g_870105d95b93503e: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_547cee5b98c1087f}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1"}]}
    g_9d4965f4226c3ca6: {f_f61b567d779d3605}
    g_b23f0141d00dbffa: query($_v0:ID!){f_6fd2d027566477e8(a_2ea90ee636339de5:$_v0){f_8d0d36016ebd1501 __typename f_61470ae6d2052e69}} {"_v0":"s_f1a50dbba88d292f"}
    g_bece96478adf6ed1: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_76e649c246dd14ce}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1","f_547cee5b98c1087f":"k-1"}]}
    g_bece96478adf6ed1: query($representations:[_Any!]!,$__context_0:String){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_b0054dd2991dd5b1:f_3dbd387aebd8c971(a_0d895dbe7b230973:$__context_0)}}} {"__context_0":"EUR","representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1","f_547cee5b98c1087f":"k-1"}]}
    g_bece96478adf6ed1: {f_74b0dd4dee2a6d52}
    "#);
}

#[ntex::test]
/// One fragment, with an aliased sibling first.
async fn deferred_context_after_an_aliased_sibling() {
    let setup = start_full(
        &path("context-root"),
        mocks(context_root_mocks(json!("EUR"))),
        "",
    )
    .await;
    let run = setup
        .check(
            r#"{ f_f61b567d779d3605 f_7550ed0490d9387a: f_6fd2d027566477e8(a_2ea90ee636339de5: "s_5d3256d72505206d") { f_8d0d36016ebd1501 } f_6fd2d027566477e8(a_2ea90ee636339de5: "s_f1a50dbba88d292f") { f_8d0d36016ebd1501 ... @defer { f_76e649c246dd14ce f_b0054dd2991dd5b1: f_3dbd387aebd8c971 } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_f61b567d779d3605":"Market","f_7550ed0490d9387a":{"f_8d0d36016ebd1501":"n-2"},"f_6fd2d027566477e8":{"f_8d0d36016ebd1501":"n-1"}},"pending":[{"id":"0","path":["f_6fd2d027566477e8"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_76e649c246dd14ce":["1/k-1"],"f_b0054dd2991dd5b1":"1/k-1/EUR"}}],"completed":[{"id":"0"}]}
    g_870105d95b93503e: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_547cee5b98c1087f}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1"}]}
    g_9d4965f4226c3ca6: {f_f61b567d779d3605}
    g_b23f0141d00dbffa: query($_v0:ID!,$_v1:ID!){f_7550ed0490d9387a:f_6fd2d027566477e8(a_2ea90ee636339de5:$_v0){f_8d0d36016ebd1501} f_6fd2d027566477e8(a_2ea90ee636339de5:$_v1){f_8d0d36016ebd1501 __typename f_61470ae6d2052e69}} {"_v0":"s_5d3256d72505206d","_v1":"s_f1a50dbba88d292f"}
    g_bece96478adf6ed1: query($representations:[_Any!]!,$__context_0:String){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_76e649c246dd14ce f_b0054dd2991dd5b1:f_3dbd387aebd8c971(a_0d895dbe7b230973:$__context_0)}}} {"__context_0":"EUR","representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1","f_547cee5b98c1087f":"k-1"}]}
    g_bece96478adf6ed1: {f_74b0dd4dee2a6d52}
    "#);
}

#[ntex::test]
/// A null context value goes out as null.
async fn deferred_context_null() {
    let setup = start_full(
        &path("context-root"),
        mocks(context_root_mocks(Value::Null)),
        "",
    )
    .await;
    let run = setup
        .check(
            r#"{ f_6fd2d027566477e8(a_2ea90ee636339de5: "s_f1a50dbba88d292f") { f_8d0d36016ebd1501 ... @defer(label: "s_12f469d04e22e7f8") { f_76e649c246dd14ce ... @defer(label: "s_64385f9767674931") { f_b0054dd2991dd5b1: f_3dbd387aebd8c971 } } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_6fd2d027566477e8":{"f_8d0d36016ebd1501":"n-1"}},"pending":[{"id":"0","path":["f_6fd2d027566477e8"],"label":"s_12f469d04e22e7f8"}],"hasNext":true}
    {"pending":[{"id":"1","path":["f_6fd2d027566477e8"],"label":"s_64385f9767674931"}],"incremental":[{"id":"0","data":{"f_76e649c246dd14ce":["1/k-1"]}}],"completed":[{"id":"0"}]}
    {"incremental":[{"id":"1","data":{"f_b0054dd2991dd5b1":"1/k-1/null"}}],"completed":[{"id":"1"}]}
    g_870105d95b93503e: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_547cee5b98c1087f}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1"}]}
    g_b23f0141d00dbffa: query($_v0:ID!){f_6fd2d027566477e8(a_2ea90ee636339de5:$_v0){f_8d0d36016ebd1501 __typename f_61470ae6d2052e69}} {"_v0":"s_f1a50dbba88d292f"}
    g_bece96478adf6ed1: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_76e649c246dd14ce}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1","f_547cee5b98c1087f":"k-1"}]}
    g_bece96478adf6ed1: query($representations:[_Any!]!,$__context_0:String){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_b0054dd2991dd5b1:f_3dbd387aebd8c971(a_0d895dbe7b230973:$__context_0)}}} {"__context_0":null,"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1","f_547cee5b98c1087f":"k-1"}]}
    g_bece96478adf6ed1: {f_74b0dd4dee2a6d52}
    "#);
}

#[ntex::test]
/// The same key sits under two parents with different context values, each keeps its own.
async fn same_key_under_different_contexts() {
    let node = json!({ "__typename": "T_0a7d72663b6a2897", "f_61470ae6d2052e69": "1", "f_547cee5b98c1087f": "one" });
    let setup = start_full(
        &path("context-repeat"),
        mocks(json!({
            "g_5e0aca8d1d734320": {
                "query": {
                    "f_86c61408453834aa": [
                        { "f_74b0dd4dee2a6d52": "EUR", "f_6fd2d027566477e8": node },
                        { "f_74b0dd4dee2a6d52": "JPY", "f_6fd2d027566477e8": node }
                    ]
                },
                "entities": [{
                    "__typename": "T_0a7d72663b6a2897",
                    "f_61470ae6d2052e69": "1",
                    "f_b0054dd2991dd5b1(a_0d895dbe7b230973: \"EUR\")": "1/EUR",
                    "f_b0054dd2991dd5b1(a_0d895dbe7b230973: \"JPY\")": "1/JPY"
                }]
            }
        })),
        "",
    )
    .await;
    let run = setup
        .check(r#"{ f_fa4a59f7e65caced: f_86c61408453834aa { f_6fd2d027566477e8 { f_61470ae6d2052e69 ... @defer { f_b0054dd2991dd5b1 } } } }"#, None)
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_fa4a59f7e65caced":[{"f_6fd2d027566477e8":{"f_61470ae6d2052e69":"1"}},{"f_6fd2d027566477e8":{"f_61470ae6d2052e69":"1"}}]},"pending":[{"id":"0","path":["f_fa4a59f7e65caced",0,"f_6fd2d027566477e8"]},{"id":"1","path":["f_fa4a59f7e65caced",1,"f_6fd2d027566477e8"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_b0054dd2991dd5b1":"1/EUR"}},{"id":"1","data":{"f_b0054dd2991dd5b1":"1/JPY"}}],"completed":[{"id":"0"},{"id":"1"}]}
    g_5e0aca8d1d734320: query($representations:[_Any!]!,$__context_0:String!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_b0054dd2991dd5b1(a_0d895dbe7b230973:$__context_0)}}} {"__context_0":"EUR","representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1"}]}
    g_5e0aca8d1d734320: query($representations:[_Any!]!,$__context_0:String!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_b0054dd2991dd5b1(a_0d895dbe7b230973:$__context_0)}}} {"__context_0":"JPY","representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1"}]}
    g_5e0aca8d1d734320: {f_fa4a59f7e65caced:f_86c61408453834aa{f_6fd2d027566477e8{f_61470ae6d2052e69 __typename} __typename f_74b0dd4dee2a6d52}}
    "#);
}

// the requirement and the client select one field with different arguments

fn requires_args_mocks() -> Value {
    json!({
        "g_d39d5844fe327901": {
            "query": {
                "f_fa7120b475f72b72": {
                    "__typename": "T_07b5db33be4709b5",
                    "f_61470ae6d2052e69": "7",
                    "f_74b0dd4dee2a6d52(a_98a8877cc129ee6e: \"s_528e2049ae7c5981\")": { "f_2329d0df30cfdf93": "EUR" },
                    "f_74b0dd4dee2a6d52(a_98a8877cc129ee6e: \"s_b6d0045b8e36bf7d\")": { "f_2329d0df30cfdf93": "USD" }
                }
            }
        },
        "g_b193b8d539b1f6bd": {
            "entities": [
                { "__typename": "T_07b5db33be4709b5", "f_61470ae6d2052e69": "7", "f_74b0dd4dee2a6d52": { "f_2329d0df30cfdf93": "USD" }, "f_9af93ebcd60993ab": "USD" }
            ]
        }
    })
}

#[ntex::test]
/// The client asks for EU, the requirement needs US.
async fn deferred_requirement_with_other_arguments() {
    let setup = start_full(&path("requires-args"), mocks(requires_args_mocks()), "").await;
    let run = setup
        .check(
            r#"{ f_fa7120b475f72b72 { f_74b0dd4dee2a6d52(a_98a8877cc129ee6e: "s_528e2049ae7c5981") { f_2329d0df30cfdf93 } ... @defer { f_9af93ebcd60993ab } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_fa7120b475f72b72":{"f_74b0dd4dee2a6d52":{"f_2329d0df30cfdf93":"EUR"}}},"pending":[{"id":"0","path":["f_fa7120b475f72b72"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_9af93ebcd60993ab":"USD"}}],"completed":[{"id":"0"}]}
    g_b193b8d539b1f6bd: query($representations:[_Any!]!){_entities(representations:$representations){...on T_07b5db33be4709b5{f_9af93ebcd60993ab}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"7","f_74b0dd4dee2a6d52":{"f_2329d0df30cfdf93":"USD"}}]}
    g_d39d5844fe327901: query($_v0:String){f_fa7120b475f72b72{f_74b0dd4dee2a6d52(a_98a8877cc129ee6e:$_v0){f_2329d0df30cfdf93} __typename f_61470ae6d2052e69 f_74b0dd4dee2a6d52_6f4b02e3:f_74b0dd4dee2a6d52(a_98a8877cc129ee6e:"s_b6d0045b8e36bf7d"){f_2329d0df30cfdf93}}} {"_v0":"s_528e2049ae7c5981"}
    "#);
}

#[ntex::test]
/// The client asks for the same arguments as the requirement.
async fn deferred_requirement_with_the_same_arguments() {
    let setup = start_full(&path("requires-args"), mocks(requires_args_mocks()), "").await;
    let run = setup
        .check(
            r#"{ f_fa7120b475f72b72 { f_74b0dd4dee2a6d52(a_98a8877cc129ee6e: "s_b6d0045b8e36bf7d") { f_2329d0df30cfdf93 } ... @defer { f_9af93ebcd60993ab } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_fa7120b475f72b72":{"f_74b0dd4dee2a6d52":{"f_2329d0df30cfdf93":"USD"}}},"pending":[{"id":"0","path":["f_fa7120b475f72b72"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_9af93ebcd60993ab":"USD"}}],"completed":[{"id":"0"}]}
    g_b193b8d539b1f6bd: query($representations:[_Any!]!){_entities(representations:$representations){...on T_07b5db33be4709b5{f_9af93ebcd60993ab}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"7","f_74b0dd4dee2a6d52":{"f_2329d0df30cfdf93":"USD"}}]}
    g_d39d5844fe327901: query($_v0:String){f_fa7120b475f72b72{f_74b0dd4dee2a6d52(a_98a8877cc129ee6e:$_v0){f_2329d0df30cfdf93} __typename f_61470ae6d2052e69 f_74b0dd4dee2a6d52_6f4b02e3:f_74b0dd4dee2a6d52(a_98a8877cc129ee6e:"s_b6d0045b8e36bf7d"){f_2329d0df30cfdf93}}} {"_v0":"s_b6d0045b8e36bf7d"}
    "#);
}

#[ntex::test]
/// Aliases on the path and on the deferred field.
async fn deferred_requirement_under_aliases() {
    let setup = start_full(&path("requires-args"), mocks(requires_args_mocks()), "").await;
    let run = setup
        .check(
            r#"{ f_293ed99857d68b8c: f_fa7120b475f72b72 { f_74b0dd4dee2a6d52(a_98a8877cc129ee6e: "s_528e2049ae7c5981") { f_2329d0df30cfdf93 } ... @defer { f_256993f04949d28d: f_9af93ebcd60993ab } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_293ed99857d68b8c":{"f_74b0dd4dee2a6d52":{"f_2329d0df30cfdf93":"EUR"}}},"pending":[{"id":"0","path":["f_293ed99857d68b8c"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_256993f04949d28d":"USD"}}],"completed":[{"id":"0"}]}
    g_b193b8d539b1f6bd: query($representations:[_Any!]!){_entities(representations:$representations){...on T_07b5db33be4709b5{f_256993f04949d28d:f_9af93ebcd60993ab}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"7","f_74b0dd4dee2a6d52":{"f_2329d0df30cfdf93":"USD"}}]}
    g_d39d5844fe327901: query($_v0:String){f_293ed99857d68b8c:f_fa7120b475f72b72{f_74b0dd4dee2a6d52(a_98a8877cc129ee6e:$_v0){f_2329d0df30cfdf93} __typename f_61470ae6d2052e69 f_74b0dd4dee2a6d52_6f4b02e3:f_74b0dd4dee2a6d52(a_98a8877cc129ee6e:"s_b6d0045b8e36bf7d"){f_2329d0df30cfdf93}}} {"_v0":"s_528e2049ae7c5981"}
    "#);
}

// deferred entity fields under lists

/// The first subgraph answers from `query`, the second answers every key, and fails the ids in `failing`.
async fn lists(query: Value, failing: &'static [&'static str]) -> Setup {
    let ids = ["one", "two", "three", "1", "2"];
    let entities: Vec<Value> = ids
        .iter()
        .map(|id| match failing.contains(id) {
            true => json!({ "__typename": "T_0a7d72663b6a2897", "f_61470ae6d2052e69": id, "f_e94ac4f362e52199": id }),
            false => json!({
                "__typename": "T_0a7d72663b6a2897",
                "f_61470ae6d2052e69": id,
                "f_f8a3a560e67e6421": id,
                "f_d9e05c2d971e2420": id,
                "f_e94ac4f362e52199": id,
                "f_3dbd387aebd8c971": format!("s-{id}")
            }),
        })
        .collect();
    let mock = mock_subgraphs(json!({
        "g_b23f0141d00dbffa": { "query": query },
        "g_cef27d63ccf35884": { "entities": entities }
    }));
    let on_request = move |req: RequestLike| {
        let request: Value = serde_json::from_slice(req.body.as_ref()?).ok()?;
        let is_second = req.path == "/g_cef27d63ccf35884";
        let mut response = mock(req)?;
        if !is_second {
            return Some(response);
        }
        // a failing key gets an error for each failing field the query asks for
        let query = request["query"].as_str().unwrap_or_default();
        let reps = request["variables"]["representations"].as_array()?;
        let errors: Vec<Value> = reps
            .iter()
            .enumerate()
            .filter(|(_, rep)| failing.contains(&rep["f_61470ae6d2052e69"].as_str().unwrap_or_default()))
            .flat_map(|(i, _)| {
                ["f_f8a3a560e67e6421", "f_d9e05c2d971e2420"]
                    .into_iter()
                    .filter(|field| query.contains(field))
                    .map(move |field| json!({ "message": "failed", "path": ["_entities", i, field] }))
            })
            .collect();
        if !errors.is_empty() {
            let mut body: Value = serde_json::from_slice(response.body.as_ref()?).ok()?;
            body["errors"] = json!(errors);
            response.body = Some(Bytes::from(body.to_string()));
        }
        Some(response)
    };
    start_full(&path("lists"), Some(Box::new(on_request)), "").await
}

fn node(id: &str) -> Value {
    json!({ "__typename": "T_0a7d72663b6a2897", "f_61470ae6d2052e69": id, "f_8d0d36016ebd1501": format!("n-{id}") })
}

fn nodes(ids: &[&str]) -> Value {
    json!(ids.iter().map(|id| node(id)).collect::<Vec<_>>())
}

#[ntex::test]
/// A nullable field fails for one item, the error goes out with that item only.
async fn nullable_failure_in_a_list() {
    let setup = lists(
        json!({ "f_d3909865adb294bf": nodes(&["one", "two", "three"]) }),
        &["two"],
    )
    .await;
    let parts = setup
        .run(
            r#"{ f_d530a496b9429b00: f_d3909865adb294bf { f_d9ee707ed3090974: f_61470ae6d2052e69 ... @defer { f_6c11f64099b60e57: f_f8a3a560e67e6421 } } }"#,
            None,
            Plain::Skip,
        )
        .await;
    assert_snapshot!(parts, @r#"
    {"data":{"f_d530a496b9429b00":[{"f_d9ee707ed3090974":"one"},{"f_d9ee707ed3090974":"two"},{"f_d9ee707ed3090974":"three"}]},"pending":[{"id":"0","path":["f_d530a496b9429b00",0]},{"id":"1","path":["f_d530a496b9429b00",1]},{"id":"2","path":["f_d530a496b9429b00",2]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_6c11f64099b60e57":"one"}},{"id":"1","data":{"f_6c11f64099b60e57":null},"errors":[{"message":"Unexpected error","path":["f_d530a496b9429b00",1],"extensions":{"code":"DOWNSTREAM_SERVICE_ERROR","service":"g_cef27d63ccf35884","affectedPath":"f_d530a496b9429b00.@"}}]},{"id":"2","data":{"f_6c11f64099b60e57":"three"}}],"completed":[{"id":"0"},{"id":"1"},{"id":"2"}]}
    g_b23f0141d00dbffa: {f_d530a496b9429b00:f_d3909865adb294bf{f_d9ee707ed3090974:f_61470ae6d2052e69 __typename f_61470ae6d2052e69}}
    g_cef27d63ccf35884: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_6c11f64099b60e57:f_f8a3a560e67e6421}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"one"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"two"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"three"}]}
    "#);
}

#[ntex::test]
/// A non-null field fails for one item, the error goes out with that item's completion only.
async fn non_null_failure_in_a_list() {
    let setup = lists(
        json!({ "f_d3909865adb294bf": nodes(&["one", "two", "three"]) }),
        &["two"],
    )
    .await;
    let parts = setup
        .run(
            r#"{ f_d530a496b9429b00: f_d3909865adb294bf { f_d9ee707ed3090974: f_61470ae6d2052e69 ... @defer { f_6c11f64099b60e57: f_d9e05c2d971e2420 } } }"#,
            None,
            Plain::Skip,
        )
        .await;
    assert_snapshot!(parts, @r#"
    {"data":{"f_d530a496b9429b00":[{"f_d9ee707ed3090974":"one"},{"f_d9ee707ed3090974":"two"},{"f_d9ee707ed3090974":"three"}]},"pending":[{"id":"0","path":["f_d530a496b9429b00",0]},{"id":"1","path":["f_d530a496b9429b00",1]},{"id":"2","path":["f_d530a496b9429b00",2]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_6c11f64099b60e57":"one"}},{"id":"2","data":{"f_6c11f64099b60e57":"three"}}],"completed":[{"id":"0"},{"id":"1","errors":[{"message":"Unexpected error","path":["f_d530a496b9429b00",1],"extensions":{"code":"DOWNSTREAM_SERVICE_ERROR","service":"g_cef27d63ccf35884","affectedPath":"f_d530a496b9429b00.@"}}]},{"id":"2"}]}
    g_b23f0141d00dbffa: {f_d530a496b9429b00:f_d3909865adb294bf{f_d9ee707ed3090974:f_61470ae6d2052e69 __typename f_61470ae6d2052e69}}
    g_cef27d63ccf35884: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_6c11f64099b60e57:f_d9e05c2d971e2420}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"one"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"two"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"three"}]}
    "#);
}

#[ntex::test]
/// Every item fails, one error per item.
async fn non_null_failure_on_every_item() {
    let setup = lists(
        json!({ "f_d3909865adb294bf": nodes(&["one", "two", "three"]) }),
        &["one", "two", "three"],
    )
    .await;
    let parts = setup
        .run(
            r#"{ f_d530a496b9429b00: f_d3909865adb294bf { f_d9ee707ed3090974: f_61470ae6d2052e69 ... @defer { f_6c11f64099b60e57: f_d9e05c2d971e2420 } } }"#,
            None,
            Plain::Skip,
        )
        .await;
    assert_snapshot!(parts, @r#"
    {"data":{"f_d530a496b9429b00":[{"f_d9ee707ed3090974":"one"},{"f_d9ee707ed3090974":"two"},{"f_d9ee707ed3090974":"three"}]},"pending":[{"id":"0","path":["f_d530a496b9429b00",0]},{"id":"1","path":["f_d530a496b9429b00",1]},{"id":"2","path":["f_d530a496b9429b00",2]}],"hasNext":true}
    {"completed":[{"id":"0","errors":[{"message":"Unexpected error","path":["f_d530a496b9429b00",0],"extensions":{"code":"DOWNSTREAM_SERVICE_ERROR","service":"g_cef27d63ccf35884","affectedPath":"f_d530a496b9429b00.@"}}]},{"id":"1","errors":[{"message":"Unexpected error","path":["f_d530a496b9429b00",1],"extensions":{"code":"DOWNSTREAM_SERVICE_ERROR","service":"g_cef27d63ccf35884","affectedPath":"f_d530a496b9429b00.@"}}]},{"id":"2","errors":[{"message":"Unexpected error","path":["f_d530a496b9429b00",2],"extensions":{"code":"DOWNSTREAM_SERVICE_ERROR","service":"g_cef27d63ccf35884","affectedPath":"f_d530a496b9429b00.@"}}]}]}
    g_b23f0141d00dbffa: {f_d530a496b9429b00:f_d3909865adb294bf{f_d9ee707ed3090974:f_61470ae6d2052e69 __typename f_61470ae6d2052e69}}
    g_cef27d63ccf35884: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_6c11f64099b60e57:f_d9e05c2d971e2420}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"one"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"two"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"three"}]}
    "#);
}

#[ntex::test]
/// Lists in lists, with aliases, two items fail.
async fn nested_lists_with_failures() {
    let setup = lists(
        json!({ "f_1ece864180845db4": [
            { "f_d3909865adb294bf": nodes(&["one", "two"]) },
            { "f_d3909865adb294bf": nodes(&["three"]) }
        ] }),
        &["two", "three"],
    )
    .await;
    let parts = setup
        .run(
            r#"{ f_fd79c4207cba180c: f_1ece864180845db4 { f_901ea4a809e139ac: f_d3909865adb294bf { f_d9ee707ed3090974: f_61470ae6d2052e69 ... @defer { f_6c11f64099b60e57: f_f8a3a560e67e6421 } } } }"#,
            None,
            Plain::Skip,
        )
        .await;
    assert_snapshot!(parts, @r#"
    {"data":{"f_fd79c4207cba180c":[{"f_901ea4a809e139ac":[{"f_d9ee707ed3090974":"one"},{"f_d9ee707ed3090974":"two"}]},{"f_901ea4a809e139ac":[{"f_d9ee707ed3090974":"three"}]}]},"pending":[{"id":"0","path":["f_fd79c4207cba180c",0,"f_901ea4a809e139ac",0]},{"id":"1","path":["f_fd79c4207cba180c",0,"f_901ea4a809e139ac",1]},{"id":"2","path":["f_fd79c4207cba180c",1,"f_901ea4a809e139ac",0]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_6c11f64099b60e57":"one"}},{"id":"1","data":{"f_6c11f64099b60e57":null},"errors":[{"message":"Unexpected error","path":["f_fd79c4207cba180c",0,"f_901ea4a809e139ac",1],"extensions":{"code":"DOWNSTREAM_SERVICE_ERROR","service":"g_cef27d63ccf35884","affectedPath":"f_fd79c4207cba180c.@.f_901ea4a809e139ac.@"}}]},{"id":"2","data":{"f_6c11f64099b60e57":null},"errors":[{"message":"Unexpected error","path":["f_fd79c4207cba180c",1,"f_901ea4a809e139ac",0],"extensions":{"code":"DOWNSTREAM_SERVICE_ERROR","service":"g_cef27d63ccf35884","affectedPath":"f_fd79c4207cba180c.@.f_901ea4a809e139ac.@"}}]}],"completed":[{"id":"0"},{"id":"1"},{"id":"2"}]}
    g_b23f0141d00dbffa: {f_fd79c4207cba180c:f_1ece864180845db4{f_901ea4a809e139ac:f_d3909865adb294bf{f_d9ee707ed3090974:f_61470ae6d2052e69 __typename f_61470ae6d2052e69}}}
    g_cef27d63ccf35884: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_6c11f64099b60e57:f_f8a3a560e67e6421}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"one"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"two"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"three"}]}
    "#);
}

#[ntex::test]
/// Lists in lists with nulls, an empty list and repeated keys.
async fn sparse_nested_lists() {
    let setup = lists(
        json!({ "f_1ece864180845db4": [
            { "f_d3909865adb294bf": [node("one"), null, node("two")] },
            null,
            { "f_d3909865adb294bf": [] },
            { "f_d3909865adb294bf": nodes(&["two", "one"]) }
        ] }),
        &[],
    )
    .await;
    let run = setup
        .check(
            r#"{ f_fd79c4207cba180c: f_1ece864180845db4 { f_901ea4a809e139ac: f_d3909865adb294bf { f_d9ee707ed3090974: f_61470ae6d2052e69 ... @defer { f_6c11f64099b60e57: f_f8a3a560e67e6421 } } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_fd79c4207cba180c":[{"f_901ea4a809e139ac":[{"f_d9ee707ed3090974":"one"},null,{"f_d9ee707ed3090974":"two"}]},null,{"f_901ea4a809e139ac":[]},{"f_901ea4a809e139ac":[{"f_d9ee707ed3090974":"two"},{"f_d9ee707ed3090974":"one"}]}]},"pending":[{"id":"0","path":["f_fd79c4207cba180c",0,"f_901ea4a809e139ac",0]},{"id":"1","path":["f_fd79c4207cba180c",0,"f_901ea4a809e139ac",2]},{"id":"2","path":["f_fd79c4207cba180c",3,"f_901ea4a809e139ac",0]},{"id":"3","path":["f_fd79c4207cba180c",3,"f_901ea4a809e139ac",1]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_6c11f64099b60e57":"one"}},{"id":"1","data":{"f_6c11f64099b60e57":"two"}},{"id":"2","data":{"f_6c11f64099b60e57":"two"}},{"id":"3","data":{"f_6c11f64099b60e57":"one"}}],"completed":[{"id":"0"},{"id":"1"},{"id":"2"},{"id":"3"}]}
    g_b23f0141d00dbffa: {f_fd79c4207cba180c:f_1ece864180845db4{f_901ea4a809e139ac:f_d3909865adb294bf{f_d9ee707ed3090974:f_61470ae6d2052e69 __typename f_61470ae6d2052e69}}}
    g_cef27d63ccf35884: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_6c11f64099b60e57:f_f8a3a560e67e6421}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"one"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"two"}]}
    "#);
}

#[ntex::test]
/// The fragment sits on an object below a list item, two items share one key.
async fn object_below_a_list_item() {
    let setup = lists(
        json!({ "f_86c61408453834aa": [{ "f_6fd2d027566477e8": node("1") }, { "f_6fd2d027566477e8": node("1") }] }),
        &[],
    )
    .await;
    let run = setup
        .check(
            r#"{ f_fa4a59f7e65caced: f_86c61408453834aa { f_6fd2d027566477e8 { f_8d0d36016ebd1501 ... @defer(label: "s_12f469d04e22e7f8") { f_b0054dd2991dd5b1: f_3dbd387aebd8c971 } } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_fa4a59f7e65caced":[{"f_6fd2d027566477e8":{"f_8d0d36016ebd1501":"n-1"}},{"f_6fd2d027566477e8":{"f_8d0d36016ebd1501":"n-1"}}]},"pending":[{"id":"0","path":["f_fa4a59f7e65caced",0,"f_6fd2d027566477e8"],"label":"s_12f469d04e22e7f8"},{"id":"1","path":["f_fa4a59f7e65caced",1,"f_6fd2d027566477e8"],"label":"s_12f469d04e22e7f8"}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_b0054dd2991dd5b1":"s-1"}},{"id":"1","data":{"f_b0054dd2991dd5b1":"s-1"}}],"completed":[{"id":"0"},{"id":"1"}]}
    g_b23f0141d00dbffa: {f_fa4a59f7e65caced:f_86c61408453834aa{f_6fd2d027566477e8{f_8d0d36016ebd1501 __typename f_61470ae6d2052e69}}}
    g_cef27d63ccf35884: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_b0054dd2991dd5b1:f_3dbd387aebd8c971}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1"}]}
    "#);
}

#[ntex::test]
/// Aliases, a deeper object below the list item, a null item.
async fn deeper_object_below_a_list_item() {
    let wrap = |id: &str| json!({ "f_34cefa060f43dc4e": { "f_6fd2d027566477e8": node(id) } });
    let setup = lists(
        json!({ "f_86c61408453834aa": [wrap("2"), null, wrap("1"), wrap("2")] }),
        &[],
    )
    .await;
    let run = setup
        .check(
            r#"{ f_fa4a59f7e65caced: f_86c61408453834aa { f_af4f45e9aaac4493: f_34cefa060f43dc4e { f_89616e5ac496d1f9: f_6fd2d027566477e8 { f_3cbfb8409b9994d6: f_8d0d36016ebd1501 ... @defer(label: "s_12f469d04e22e7f8") { f_b0054dd2991dd5b1: f_3dbd387aebd8c971 } } } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_fa4a59f7e65caced":[{"f_af4f45e9aaac4493":{"f_89616e5ac496d1f9":{"f_3cbfb8409b9994d6":"n-2"}}},null,{"f_af4f45e9aaac4493":{"f_89616e5ac496d1f9":{"f_3cbfb8409b9994d6":"n-1"}}},{"f_af4f45e9aaac4493":{"f_89616e5ac496d1f9":{"f_3cbfb8409b9994d6":"n-2"}}}]},"pending":[{"id":"0","path":["f_fa4a59f7e65caced",0,"f_af4f45e9aaac4493","f_89616e5ac496d1f9"],"label":"s_12f469d04e22e7f8"},{"id":"1","path":["f_fa4a59f7e65caced",2,"f_af4f45e9aaac4493","f_89616e5ac496d1f9"],"label":"s_12f469d04e22e7f8"},{"id":"2","path":["f_fa4a59f7e65caced",3,"f_af4f45e9aaac4493","f_89616e5ac496d1f9"],"label":"s_12f469d04e22e7f8"}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_b0054dd2991dd5b1":"s-2"}},{"id":"1","data":{"f_b0054dd2991dd5b1":"s-1"}},{"id":"2","data":{"f_b0054dd2991dd5b1":"s-2"}}],"completed":[{"id":"0"},{"id":"1"},{"id":"2"}]}
    g_b23f0141d00dbffa: {f_fa4a59f7e65caced:f_86c61408453834aa{f_af4f45e9aaac4493:f_34cefa060f43dc4e{f_89616e5ac496d1f9:f_6fd2d027566477e8{f_3cbfb8409b9994d6:f_8d0d36016ebd1501 __typename f_61470ae6d2052e69}}}}
    g_cef27d63ccf35884: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_b0054dd2991dd5b1:f_3dbd387aebd8c971}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"2"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1"}]}
    "#);
}

#[ntex::test]
/// Two lists, then an object, with nulls and an empty list.
async fn object_below_two_lists() {
    let wrap = |id: Option<&str>| match id {
        Some(id) => json!({ "f_6fd2d027566477e8": node(id) }),
        None => Value::Null,
    };
    let setup = lists(
        json!({ "f_1ece864180845db4": [
            { "f_86c61408453834aa": [wrap(Some("1")), wrap(None), wrap(Some("2"))] },
            null,
            { "f_86c61408453834aa": [] },
            { "f_86c61408453834aa": [wrap(Some("2")), wrap(Some("1"))] }
        ] }),
        &[],
    )
    .await;
    let run = setup
        .check(
            r#"{ f_fd79c4207cba180c: f_1ece864180845db4 { f_fa4a59f7e65caced: f_86c61408453834aa { f_89616e5ac496d1f9: f_6fd2d027566477e8 { f_8d0d36016ebd1501 ... @defer(label: "s_12f469d04e22e7f8") { f_b0054dd2991dd5b1: f_3dbd387aebd8c971 } } } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_fd79c4207cba180c":[{"f_fa4a59f7e65caced":[{"f_89616e5ac496d1f9":{"f_8d0d36016ebd1501":"n-1"}},null,{"f_89616e5ac496d1f9":{"f_8d0d36016ebd1501":"n-2"}}]},null,{"f_fa4a59f7e65caced":[]},{"f_fa4a59f7e65caced":[{"f_89616e5ac496d1f9":{"f_8d0d36016ebd1501":"n-2"}},{"f_89616e5ac496d1f9":{"f_8d0d36016ebd1501":"n-1"}}]}]},"pending":[{"id":"0","path":["f_fd79c4207cba180c",0,"f_fa4a59f7e65caced",0,"f_89616e5ac496d1f9"],"label":"s_12f469d04e22e7f8"},{"id":"1","path":["f_fd79c4207cba180c",0,"f_fa4a59f7e65caced",2,"f_89616e5ac496d1f9"],"label":"s_12f469d04e22e7f8"},{"id":"2","path":["f_fd79c4207cba180c",3,"f_fa4a59f7e65caced",0,"f_89616e5ac496d1f9"],"label":"s_12f469d04e22e7f8"},{"id":"3","path":["f_fd79c4207cba180c",3,"f_fa4a59f7e65caced",1,"f_89616e5ac496d1f9"],"label":"s_12f469d04e22e7f8"}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_b0054dd2991dd5b1":"s-1"}},{"id":"1","data":{"f_b0054dd2991dd5b1":"s-2"}},{"id":"2","data":{"f_b0054dd2991dd5b1":"s-2"}},{"id":"3","data":{"f_b0054dd2991dd5b1":"s-1"}}],"completed":[{"id":"0"},{"id":"1"},{"id":"2"},{"id":"3"}]}
    g_b23f0141d00dbffa: {f_fd79c4207cba180c:f_1ece864180845db4{f_fa4a59f7e65caced:f_86c61408453834aa{f_89616e5ac496d1f9:f_6fd2d027566477e8{f_8d0d36016ebd1501 __typename f_61470ae6d2052e69}}}}
    g_cef27d63ccf35884: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_b0054dd2991dd5b1:f_3dbd387aebd8c971}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"1"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"2"}]}
    "#);
}

#[ntex::test]
/// Two fragments share a non-null field that fails for one item: both fragments of that item
/// fail, the other items are fine.
async fn two_defers_share_a_failing_field() {
    let setup = lists(
        json!({ "f_d3909865adb294bf": nodes(&["one", "two", "three"]) }),
        &["two"],
    )
    .await;
    let mut run = setup
        .send(
            r#"{ f_d530a496b9429b00: f_d3909865adb294bf { f_d9ee707ed3090974: f_61470ae6d2052e69 ... @defer(label: "s_0c0781aabff979d7") { f_6c11f64099b60e57: f_d9e05c2d971e2420 f_e94ac4f362e52199 } ... @defer(label: "s_77d5c81132274493") { f_6c11f64099b60e57: f_d9e05c2d971e2420 } } }"#,
            None,
        )
        .await;
    // Whichever sibling arrives first delivers the shared field. Check it
    // there, then snapshot the rest of each fragment independently.
    assert_eq!(run.parts.len(), 3);
    let first = &mut run.parts[1];
    let entries = first["incremental"].as_array_mut().unwrap();
    assert_eq!(entries.len(), 2);
    for (entry, (i, value)) in entries.iter_mut().zip([(0, "one"), (2, "three")]) {
        let id = entry["id"].as_str().unwrap().parse::<usize>().unwrap();
        assert!(id == i || id == i + 3);
        let data = entry["data"].as_object_mut().unwrap();
        assert_eq!(data.remove("f_6c11f64099b60e57"), Some(json!(value)));
    }
    if entries.iter().all(|e| e["data"] == json!({})) {
        first.as_object_mut().unwrap().remove("incremental");
    }
    let mut lines = canonical_parts(&run.parts);
    lines.extend(run.text.lines().skip(run.parts.len()).map(str::to_owned));
    let parts = lines.join("\n");
    assert_snapshot!(parts, @r#"
    {"data":{"f_d530a496b9429b00":[{"f_d9ee707ed3090974":"one"},{"f_d9ee707ed3090974":"two"},{"f_d9ee707ed3090974":"three"}]},"pending":[{"id":"0","path":["f_d530a496b9429b00",0],"label":"s_0c0781aabff979d7"},{"id":"1","path":["f_d530a496b9429b00",1],"label":"s_0c0781aabff979d7"},{"id":"2","path":["f_d530a496b9429b00",2],"label":"s_0c0781aabff979d7"},{"id":"3","path":["f_d530a496b9429b00",0],"label":"s_77d5c81132274493"},{"id":"4","path":["f_d530a496b9429b00",1],"label":"s_77d5c81132274493"},{"id":"5","path":["f_d530a496b9429b00",2],"label":"s_77d5c81132274493"}],"hasNext":true}
    {"completed":[{"id":"3"},{"id":"4","errors":[{"message":"Unexpected error","path":["f_d530a496b9429b00",1],"extensions":{"code":"DOWNSTREAM_SERVICE_ERROR","service":"g_cef27d63ccf35884","affectedPath":"f_d530a496b9429b00.@"}}]},{"id":"5"}]}
    {"incremental":[{"id":"0","data":{"f_e94ac4f362e52199":"one"}},{"id":"2","data":{"f_e94ac4f362e52199":"three"}}],"completed":[{"id":"0"},{"id":"1","errors":[{"message":"Unexpected error","path":["f_d530a496b9429b00",1],"extensions":{"code":"DOWNSTREAM_SERVICE_ERROR","service":"g_cef27d63ccf35884","affectedPath":"f_d530a496b9429b00.@"}}]},{"id":"2"}]}
    g_b23f0141d00dbffa: {f_d530a496b9429b00:f_d3909865adb294bf{f_d9ee707ed3090974:f_61470ae6d2052e69 __typename f_61470ae6d2052e69}}
    g_cef27d63ccf35884: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_6c11f64099b60e57:f_d9e05c2d971e2420 f_e94ac4f362e52199}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"one"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"two"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"three"}]}
    g_cef27d63ccf35884: query($representations:[_Any!]!){_entities(representations:$representations){...on T_0a7d72663b6a2897{f_6c11f64099b60e57:f_d9e05c2d971e2420}}} {"representations":[{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"one"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"two"},{"__typename":"T_0a7d72663b6a2897","f_61470ae6d2052e69":"three"}]}
    "#);
}

// a deferred key lookup at a nested object

fn nested_target_mocks(target: Value) -> Value {
    json!({
        "g_d39d5844fe327901": {
            "query": {
                "f_fa7120b475f72b72": { "f_d1341228385d0a0f": target },
                "f_d1341228385d0a0f": { "__typename": "T_41877164daac8bac", "f_61470ae6d2052e69": "7" }
            }
        },
        "g_b193b8d539b1f6bd": { "entities": [{ "__typename": "T_41877164daac8bac", "f_61470ae6d2052e69": "7", "f_9af93ebcd60993ab": "CAD" }] }
    })
}

#[ntex::test]
/// One root call, one key call.
async fn deferred_lookup_at_a_nested_object() {
    let setup = start_full(
        &path("nested-target"),
        mocks(nested_target_mocks(
            json!({ "__typename": "T_41877164daac8bac", "f_61470ae6d2052e69": "7" }),
        )),
        "",
    )
    .await;
    let run = setup
        .check(r#"{ f_fa7120b475f72b72 { f_d1341228385d0a0f { f_61470ae6d2052e69 ... @defer { f_9af93ebcd60993ab } } } }"#, None)
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_fa7120b475f72b72":{"f_d1341228385d0a0f":{"f_61470ae6d2052e69":"7"}}},"pending":[{"id":"0","path":["f_fa7120b475f72b72","f_d1341228385d0a0f"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_9af93ebcd60993ab":"CAD"}}],"completed":[{"id":"0"}]}
    g_b193b8d539b1f6bd: query($representations:[_Any!]!){_entities(representations:$representations){...on T_41877164daac8bac{f_9af93ebcd60993ab}}} {"representations":[{"__typename":"T_41877164daac8bac","f_61470ae6d2052e69":"7"}]}
    g_d39d5844fe327901: {f_fa7120b475f72b72{f_d1341228385d0a0f{f_61470ae6d2052e69 __typename}}}
    "#);
}

#[ntex::test]
/// The parent is null: nothing pending, no key call.
async fn deferred_lookup_under_a_null_object() {
    let setup = start_full(
        &path("nested-target"),
        mocks(nested_target_mocks(Value::Null)),
        "",
    )
    .await;
    let run = setup
        .check(r#"{ f_fa7120b475f72b72 { f_d1341228385d0a0f { f_61470ae6d2052e69 ... @defer { f_9af93ebcd60993ab } } } }"#, None)
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_fa7120b475f72b72":{"f_d1341228385d0a0f":null}}}
    g_d39d5844fe327901: {f_fa7120b475f72b72{f_d1341228385d0a0f{f_61470ae6d2052e69 __typename}}}
    "#);
}

// a deferred field that requires a list from the parent subgraph

fn projected_mocks() -> Value {
    json!({
        "g_d39d5844fe327901": {
            "query": {
                "f_a8268d75c6145d9e": {
                    "__typename": "T_07b5db33be4709b5",
                    "f_61470ae6d2052e69": "u1",
                    "f_be87ac738f2f11c3(a_1996f891e3db1b62: \"s_64f1ebc9272c5930\")": [
                        { "f_61470ae6d2052e69": "a1", "f_63c51fe916df9eb0": "10001", "f_ff25529caa4c32fa": true },
                        { "f_61470ae6d2052e69": "a2", "f_63c51fe916df9eb0": "90210", "f_ff25529caa4c32fa": false }
                    ],
                    "f_be87ac738f2f11c3(a_1996f891e3db1b62: \"s_7415e577f46a9833\")": [{ "f_61470ae6d2052e69": "c1", "f_63c51fe916df9eb0": "11111", "f_ff25529caa4c32fa": true }]
                }
            },
            "entities": [{
                "__typename": "T_07b5db33be4709b5",
                "f_61470ae6d2052e69": "u1",
                "f_be87ac738f2f11c3(a_1996f891e3db1b62: \"s_64f1ebc9272c5930\")": [
                    { "f_61470ae6d2052e69": "a1", "f_63c51fe916df9eb0": "10001", "f_ff25529caa4c32fa": true },
                    { "f_61470ae6d2052e69": "a2", "f_63c51fe916df9eb0": "90210", "f_ff25529caa4c32fa": false }
                ]
            }]
        },
        "g_b193b8d539b1f6bd": {
            "entities": [{
                "__typename": "T_07b5db33be4709b5",
                "f_61470ae6d2052e69": "u1",
                "f_be87ac738f2f11c3": [{ "f_61470ae6d2052e69": "a1", "f_63c51fe916df9eb0": "10001" }, { "f_61470ae6d2052e69": "a2", "f_63c51fe916df9eb0": "90210" }],
                "f_3dbd387aebd8c971": "10001,90210",
                "f_d6516f7165034efe": "a1,a2"
            }]
        }
    })
}

#[ntex::test]
/// The parent call reads the list, the deferred part only calls `b`: two calls, as without
/// `@defer`.
async fn deferred_projected_requirement() {
    let setup = start_full(&path("projected"), mocks(projected_mocks()), "").await;
    let run = setup
        .check(
            r#"{ f_a8268d75c6145d9e { f_61470ae6d2052e69 ... @defer { f_3dbd387aebd8c971 } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_a8268d75c6145d9e":{"f_61470ae6d2052e69":"u1"}},"pending":[{"id":"0","path":["f_a8268d75c6145d9e"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_3dbd387aebd8c971":"10001,90210"}}],"completed":[{"id":"0"}]}
    g_b193b8d539b1f6bd: query($representations:[_Any!]!){_entities(representations:$representations){...on T_07b5db33be4709b5{f_3dbd387aebd8c971}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"u1","f_be87ac738f2f11c3":[{"f_63c51fe916df9eb0":"10001"},{"f_63c51fe916df9eb0":"90210"}]}]}
    g_d39d5844fe327901: {f_a8268d75c6145d9e{f_61470ae6d2052e69 __typename f_be87ac738f2f11c3_4d8d84c1:f_be87ac738f2f11c3(a_1996f891e3db1b62:"s_64f1ebc9272c5930"){f_63c51fe916df9eb0}}}
    "#);
}

#[ntex::test]
/// An aliased sibling reads the same list with the same arguments.
async fn deferred_projected_requirement_with_a_sibling() {
    let setup = start_full(&path("projected"), mocks(projected_mocks()), "").await;
    let run = setup
        .check(
            r#"{ f_7550ed0490d9387a: f_a8268d75c6145d9e { f_be87ac738f2f11c3(a_1996f891e3db1b62: "s_64f1ebc9272c5930") { f_63c51fe916df9eb0 } } f_a8268d75c6145d9e { f_61470ae6d2052e69 ... @defer { f_3dbd387aebd8c971 } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_7550ed0490d9387a":{"f_be87ac738f2f11c3":[{"f_63c51fe916df9eb0":"10001"},{"f_63c51fe916df9eb0":"90210"}]},"f_a8268d75c6145d9e":{"f_61470ae6d2052e69":"u1"}},"pending":[{"id":"0","path":["f_a8268d75c6145d9e"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_3dbd387aebd8c971":"10001,90210"}}],"completed":[{"id":"0"}]}
    g_b193b8d539b1f6bd: query($representations:[_Any!]!){_entities(representations:$representations){...on T_07b5db33be4709b5{f_3dbd387aebd8c971}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"u1","f_be87ac738f2f11c3":[{"f_63c51fe916df9eb0":"10001"},{"f_63c51fe916df9eb0":"90210"}]}]}
    g_d39d5844fe327901: query($_v0:String){f_7550ed0490d9387a:f_a8268d75c6145d9e{f_be87ac738f2f11c3(a_1996f891e3db1b62:$_v0){f_63c51fe916df9eb0}} f_a8268d75c6145d9e{f_61470ae6d2052e69 __typename f_be87ac738f2f11c3_4d8d84c1:f_be87ac738f2f11c3(a_1996f891e3db1b62:"s_64f1ebc9272c5930"){f_63c51fe916df9eb0}}} {"_v0":"s_64f1ebc9272c5930"}
    "#);
}

#[ntex::test]
/// The client reads the list with other arguments, the requirement keeps its own.
async fn deferred_projected_requirement_with_other_arguments() {
    let setup = start_full(&path("projected"), mocks(projected_mocks()), "").await;
    let run = setup
        .check(
            r#"{ f_a8268d75c6145d9e { f_61470ae6d2052e69 f_59e37b77ed4c1cb6: f_be87ac738f2f11c3(a_1996f891e3db1b62: "s_7415e577f46a9833") { f_63c51fe916df9eb0 } ... @defer { f_3dbd387aebd8c971 } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_a8268d75c6145d9e":{"f_61470ae6d2052e69":"u1","f_59e37b77ed4c1cb6":[{"f_63c51fe916df9eb0":"11111"}]}},"pending":[{"id":"0","path":["f_a8268d75c6145d9e"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_3dbd387aebd8c971":"10001,90210"}}],"completed":[{"id":"0"}]}
    g_b193b8d539b1f6bd: query($representations:[_Any!]!){_entities(representations:$representations){...on T_07b5db33be4709b5{f_3dbd387aebd8c971}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"u1","f_be87ac738f2f11c3":[{"f_63c51fe916df9eb0":"10001"},{"f_63c51fe916df9eb0":"90210"}]}]}
    g_d39d5844fe327901: query($_v0:String){f_a8268d75c6145d9e{f_61470ae6d2052e69 f_59e37b77ed4c1cb6:f_be87ac738f2f11c3(a_1996f891e3db1b62:$_v0){f_63c51fe916df9eb0} __typename f_be87ac738f2f11c3_4d8d84c1:f_be87ac738f2f11c3(a_1996f891e3db1b62:"s_64f1ebc9272c5930"){f_63c51fe916df9eb0}}} {"_v0":"s_7415e577f46a9833"}
    "#);
}

#[ntex::test]
/// The deferred part selects the same list, the requirement's `zip` stays out of it.
async fn deferred_output_overlaps_the_requirement() {
    let setup = start_full(&path("projected"), mocks(projected_mocks()), "").await;
    let run = setup
        .check(
            r#"{ f_a8268d75c6145d9e { f_61470ae6d2052e69 ... @defer { f_be87ac738f2f11c3(a_1996f891e3db1b62: "s_64f1ebc9272c5930") { f_ff25529caa4c32fa } f_3dbd387aebd8c971 } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_a8268d75c6145d9e":{"f_61470ae6d2052e69":"u1"}},"pending":[{"id":"0","path":["f_a8268d75c6145d9e"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_be87ac738f2f11c3":[{"f_ff25529caa4c32fa":true},{"f_ff25529caa4c32fa":false}],"f_3dbd387aebd8c971":"10001,90210"}}],"completed":[{"id":"0"}]}
    g_b193b8d539b1f6bd: query($representations:[_Any!]!){_entities(representations:$representations){...on T_07b5db33be4709b5{f_3dbd387aebd8c971}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"u1","f_be87ac738f2f11c3":[{"f_63c51fe916df9eb0":"10001"},{"f_63c51fe916df9eb0":"90210"}]}]}
    g_d39d5844fe327901: query($representations:[_Any!]!,$_v0:String){_entities(representations:$representations){...on T_07b5db33be4709b5{f_be87ac738f2f11c3(a_1996f891e3db1b62:$_v0){f_ff25529caa4c32fa}}}} {"_v0":"s_64f1ebc9272c5930","representations":[{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"u1"}]}
    g_d39d5844fe327901: {f_a8268d75c6145d9e{f_61470ae6d2052e69 __typename f_be87ac738f2f11c3_4d8d84c1:f_be87ac738f2f11c3(a_1996f891e3db1b62:"s_64f1ebc9272c5930"){f_63c51fe916df9eb0}}}
    "#);
}

#[ntex::test]
/// A client alias named like the required field.
async fn client_alias_named_like_the_requirement() {
    let setup = start_full(&path("projected"), mocks(projected_mocks()), "").await;
    let run = setup
        .check(
            r#"{ f_a8268d75c6145d9e { f_61470ae6d2052e69 ... @defer { f_7550ed0490d9387a: f_be87ac738f2f11c3(a_1996f891e3db1b62: "s_64f1ebc9272c5930") { f_61470ae6d2052e69: f_ff25529caa4c32fa } f_d6516f7165034efe } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_a8268d75c6145d9e":{"f_61470ae6d2052e69":"u1"}},"pending":[{"id":"0","path":["f_a8268d75c6145d9e"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_7550ed0490d9387a":[{"f_61470ae6d2052e69":true},{"f_61470ae6d2052e69":false}],"f_d6516f7165034efe":"a1,a2"}}],"completed":[{"id":"0"}]}
    g_b193b8d539b1f6bd: query($representations:[_Any!]!){_entities(representations:$representations){...on T_07b5db33be4709b5{f_d6516f7165034efe}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"u1","f_be87ac738f2f11c3":[{"f_61470ae6d2052e69":"a1"},{"f_61470ae6d2052e69":"a2"}]}]}
    g_d39d5844fe327901: query($representations:[_Any!]!,$_v0:String){_entities(representations:$representations){...on T_07b5db33be4709b5{f_7550ed0490d9387a:f_be87ac738f2f11c3(a_1996f891e3db1b62:$_v0){f_61470ae6d2052e69:f_ff25529caa4c32fa}}}} {"_v0":"s_64f1ebc9272c5930","representations":[{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"u1"}]}
    g_d39d5844fe327901: {f_a8268d75c6145d9e{f_61470ae6d2052e69 __typename f_61470ae6d2052e69_811c9dc5:f_61470ae6d2052e69 f_be87ac738f2f11c3_4d8d84c1:f_be87ac738f2f11c3(a_1996f891e3db1b62:"s_64f1ebc9272c5930"){f_61470ae6d2052e69_811c9dc5:f_61470ae6d2052e69}}}
    "#);
}

// two deferred key lookups, one has a null in its compound key

fn compound_key_mocks(zip: Value) -> Value {
    json!({
        "g_713b0c271f3bb515": {
            "query": {
                "f_a8268d75c6145d9e": { "__typename": "T_07b5db33be4709b5", "f_61470ae6d2052e69": "7", "f_676679b945d26250": "17", "f_63c51fe916df9eb0": zip },
                "f_bb7cb5f40bb9e4bd": [
                    { "__typename": "T_07b5db33be4709b5", "f_61470ae6d2052e69": "7", "f_676679b945d26250": "17", "f_63c51fe916df9eb0": "90210" },
                    { "__typename": "T_07b5db33be4709b5", "f_61470ae6d2052e69": "7", "f_676679b945d26250": "17", "f_63c51fe916df9eb0": null },
                    { "__typename": "T_07b5db33be4709b5", "f_61470ae6d2052e69": "9", "f_676679b945d26250": "17", "f_63c51fe916df9eb0": null }
                ]
            }
        },
        "g_e695ae97d434849d": {
            "entities": [
                { "__typename": "T_07b5db33be4709b5", "f_61470ae6d2052e69": "7", "f_433be7a389a75f7f": "ok", "f_433be7a389a75f7f(a_42f72679fea1f4e9: \"s_f5a54eb153a0116a\")": "ok" },
                { "__typename": "T_07b5db33be4709b5", "f_61470ae6d2052e69": "9", "f_433be7a389a75f7f": "ok", "f_433be7a389a75f7f(a_42f72679fea1f4e9: \"s_f5a54eb153a0116a\")": "ok" }
            ]
        },
        "g_feb4472ead8c3f34": {
            "entities": [
                { "__typename": "T_07b5db33be4709b5", "f_676679b945d26250": "17", "f_63c51fe916df9eb0": "90210", "f_3dbd387aebd8c971": "90210" },
                { "__typename": "T_07b5db33be4709b5", "f_676679b945d26250": "17", "f_63c51fe916df9eb0": null, "f_3dbd387aebd8c971": null }
            ]
        }
    })
}

#[ntex::test]
/// Both lookups run.
async fn independent_lookups() {
    let setup = start_full(
        &path("compound-key"),
        mocks(compound_key_mocks(json!("90210"))),
        "",
    )
    .await;
    let run = setup
        .check(r#"{ f_a8268d75c6145d9e { f_61470ae6d2052e69 ... @defer { f_1ae6fcde18c8b91f: f_3dbd387aebd8c971 f_6dd3fe628fdb8fad: f_433be7a389a75f7f } } }"#, None)
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_a8268d75c6145d9e":{"f_61470ae6d2052e69":"7"}},"pending":[{"id":"0","path":["f_a8268d75c6145d9e"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_1ae6fcde18c8b91f":"90210","f_6dd3fe628fdb8fad":"ok"}}],"completed":[{"id":"0"}]}
    g_713b0c271f3bb515: {f_a8268d75c6145d9e{f_61470ae6d2052e69 __typename f_676679b945d26250 f_63c51fe916df9eb0}}
    g_e695ae97d434849d: query($representations:[_Any!]!){_entities(representations:$representations){...on T_07b5db33be4709b5{f_6dd3fe628fdb8fad:f_433be7a389a75f7f}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"7"}]}
    g_feb4472ead8c3f34: query($representations:[_Any!]!){_entities(representations:$representations){...on T_07b5db33be4709b5{f_1ae6fcde18c8b91f:f_3dbd387aebd8c971}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_676679b945d26250":"17","f_63c51fe916df9eb0":"90210"}]}
    "#);
}

#[ntex::test]
/// A null in the compound key doesn't take the other lookup down.
async fn independent_lookups_with_a_null_key_field() {
    let setup = start_full(
        &path("compound-key"),
        mocks(compound_key_mocks(Value::Null)),
        "",
    )
    .await;
    let run = setup
        .check(r#"{ f_a8268d75c6145d9e { f_61470ae6d2052e69 ... @defer { f_1ae6fcde18c8b91f: f_3dbd387aebd8c971 f_6dd3fe628fdb8fad: f_433be7a389a75f7f } } }"#, None)
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_a8268d75c6145d9e":{"f_61470ae6d2052e69":"7"}},"pending":[{"id":"0","path":["f_a8268d75c6145d9e"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_1ae6fcde18c8b91f":null,"f_6dd3fe628fdb8fad":"ok"}}],"completed":[{"id":"0"}]}
    g_713b0c271f3bb515: {f_a8268d75c6145d9e{f_61470ae6d2052e69 __typename f_676679b945d26250 f_63c51fe916df9eb0}}
    g_e695ae97d434849d: query($representations:[_Any!]!){_entities(representations:$representations){...on T_07b5db33be4709b5{f_6dd3fe628fdb8fad:f_433be7a389a75f7f}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"7"}]}
    g_feb4472ead8c3f34: query($representations:[_Any!]!){_entities(representations:$representations){...on T_07b5db33be4709b5{f_1ae6fcde18c8b91f:f_3dbd387aebd8c971}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_676679b945d26250":"17","f_63c51fe916df9eb0":null}]}
    "#);
}

#[ntex::test]
/// The same on list items, with a variable for one of the lookups.
async fn independent_lookups_on_list_items() {
    let setup = start_full(
        &path("compound-key"),
        mocks(compound_key_mocks(Value::Null)),
        "",
    )
    .await;
    let run = setup
        .check(
            r#"query($v_c3c9191b11968352: String = "s_f5a54eb153a0116a") { f_bb7cb5f40bb9e4bd { f_61470ae6d2052e69 ... @defer { f_1ae6fcde18c8b91f: f_3dbd387aebd8c971 f_6dd3fe628fdb8fad: f_433be7a389a75f7f(a_42f72679fea1f4e9: $v_c3c9191b11968352) } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_bb7cb5f40bb9e4bd":[{"f_61470ae6d2052e69":"7"},{"f_61470ae6d2052e69":"7"},{"f_61470ae6d2052e69":"9"}]},"pending":[{"id":"0","path":["f_bb7cb5f40bb9e4bd",0]},{"id":"1","path":["f_bb7cb5f40bb9e4bd",1]},{"id":"2","path":["f_bb7cb5f40bb9e4bd",2]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_1ae6fcde18c8b91f":"90210","f_6dd3fe628fdb8fad":"ok"}},{"id":"1","data":{"f_1ae6fcde18c8b91f":null,"f_6dd3fe628fdb8fad":"ok"}},{"id":"2","data":{"f_1ae6fcde18c8b91f":null,"f_6dd3fe628fdb8fad":"ok"}}],"completed":[{"id":"0"},{"id":"1"},{"id":"2"}]}
    g_713b0c271f3bb515: {f_bb7cb5f40bb9e4bd{f_61470ae6d2052e69 __typename f_676679b945d26250 f_63c51fe916df9eb0}}
    g_e695ae97d434849d: query($representations:[_Any!]!,$v_c3c9191b11968352:String = "s_f5a54eb153a0116a"){_entities(representations:$representations){...on T_07b5db33be4709b5{f_6dd3fe628fdb8fad:f_433be7a389a75f7f(a_42f72679fea1f4e9:$v_c3c9191b11968352)}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"7"},{"__typename":"T_07b5db33be4709b5","f_61470ae6d2052e69":"9"}],"v_c3c9191b11968352":"s_f5a54eb153a0116a"}
    g_feb4472ead8c3f34: query($representations:[_Any!]!){_entities(representations:$representations){...on T_07b5db33be4709b5{f_1ae6fcde18c8b91f:f_3dbd387aebd8c971}}} {"representations":[{"__typename":"T_07b5db33be4709b5","f_676679b945d26250":"17","f_63c51fe916df9eb0":"90210"},{"__typename":"T_07b5db33be4709b5","f_676679b945d26250":"17","f_63c51fe916df9eb0":null}]}
    "#);
}

// labelled deferred fragments under two union members, written alike otherwise

fn union_labels_mocks() -> Value {
    let member = |ty: &str, id: &str| json!({ "__typename": ty, "f_661b4ebfe1fd4f84": { "__typename": "T_500814ecdfc937d2", "f_891e20d3d0e58e07": id } });
    json!({
        "g_b1002edc1deac73b": {
            "query": {
                "f_c93a83b5787a31ec": {
                    "__typename": "T_5652bbb53ec1b1a2",
                    "f_891e20d3d0e58e07": "0",
                    "f_14c6fabbcbdbcbfe": [member("T_fbb829b3e30cef64", "1"), member("T_571d75d50e96de9c", "2")]
                }
            }
        },
        "g_fb8c7d612a446970": {
            "entities": [
                { "__typename": "T_500814ecdfc937d2", "f_891e20d3d0e58e07": "1", "f_c6ae0608542b5f7c": 10 },
                { "__typename": "T_500814ecdfc937d2", "f_891e20d3d0e58e07": "2", "f_c6ae0608542b5f7c": 20 }
            ]
        }
    })
}

#[ntex::test]
/// The two fragments differ only by label, so one fetch serves both: the label names the
/// fragment in the response, it doesn't change what's fetched.
async fn labelled_defers_under_two_union_members() {
    let setup = start_full(&path("union-labels"), mocks(union_labels_mocks()), "").await;
    let run = setup
        .check(
            r#"{ f_c93a83b5787a31ec { f_14c6fabbcbdbcbfe { ... on T_fbb829b3e30cef64 { ... @defer(label: "x") { f_661b4ebfe1fd4f84 { f_c6ae0608542b5f7c } } } ... on T_571d75d50e96de9c { ... @defer(label: "y") { f_661b4ebfe1fd4f84 { f_c6ae0608542b5f7c } } } } } }"#,
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_c93a83b5787a31ec":{"f_14c6fabbcbdbcbfe":[{},{}]}},"pending":[{"id":"0","path":["f_c93a83b5787a31ec","f_14c6fabbcbdbcbfe",0],"label":"x"},{"id":"1","path":["f_c93a83b5787a31ec","f_14c6fabbcbdbcbfe",1],"label":"y"}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_661b4ebfe1fd4f84":{"f_c6ae0608542b5f7c":10}}},{"id":"1","data":{"f_661b4ebfe1fd4f84":{"f_c6ae0608542b5f7c":20}}}],"completed":[{"id":"0"},{"id":"1"}]}
    g_b1002edc1deac73b: {f_c93a83b5787a31ec{f_14c6fabbcbdbcbfe{...on T_fbb829b3e30cef64{f_661b4ebfe1fd4f84{..._s7}} ...on T_571d75d50e96de9c{f_661b4ebfe1fd4f84{..._s7}} __typename}}} fragment _s7 on T_500814ecdfc937d2{__typename f_891e20d3d0e58e07}
    g_fb8c7d612a446970: query($representations:[_Any!]!){_entities(representations:$representations){...on T_500814ecdfc937d2{f_c6ae0608542b5f7c}}} {"representations":[{"__typename":"T_500814ecdfc937d2","f_891e20d3d0e58e07":"1"},{"__typename":"T_500814ecdfc937d2","f_891e20d3d0e58e07":"2"}]}
    "#);
}

// a list under two union members, deferred under one and plain under the other

fn union_lists_mocks() -> Value {
    let item = |ty: &str, id: &str| json!({ "__typename": ty, "f_661b4ebfe1fd4f84": { "__typename": "T_500814ecdfc937d2", "f_891e20d3d0e58e07": id } });
    json!({
        "g_b1002edc1deac73b": {
            "query": {
                "f_c93a83b5787a31ec": {
                    "__typename": "T_5652bbb53ec1b1a2",
                    "f_891e20d3d0e58e07": "0",
                    "f_14c6fabbcbdbcbfe": [
                        { "__typename": "T_fbb829b3e30cef64", "f_7a0d06a5adfdabfe": [item("T_9916b49e31e27598", "1")] },
                        { "__typename": "T_571d75d50e96de9c", "f_7a0d06a5adfdabfe": [item("T_1f0128663d339ea7", "2")] }
                    ]
                }
            }
        },
        "g_fb8c7d612a446970": {
            "entities": [
                { "__typename": "T_500814ecdfc937d2", "f_891e20d3d0e58e07": "1", "f_c6ae0608542b5f7c": 10 },
                { "__typename": "T_500814ecdfc937d2", "f_891e20d3d0e58e07": "2", "f_c6ae0608542b5f7c": 20 }
            ]
        }
    })
}

#[ntex::test]
/// The plain copy comes in the first part, with a fetch of its own.
async fn list_deferred_under_one_union_member_and_plain_under_another() {
    let setup = start_full(&path("union-labels"), mocks(union_lists_mocks()), "").await;
    let run = setup
        .check(
            "{ f_c93a83b5787a31ec { f_14c6fabbcbdbcbfe { ... on T_fbb829b3e30cef64 { f_7a0d06a5adfdabfe { ... on T_9916b49e31e27598 { ... @defer { f_661b4ebfe1fd4f84 { f_c6ae0608542b5f7c } } } } } ... on T_571d75d50e96de9c { f_7a0d06a5adfdabfe { ... on T_1f0128663d339ea7 { f_661b4ebfe1fd4f84 { f_c6ae0608542b5f7c } } } } } } }",
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"f_c93a83b5787a31ec":{"f_14c6fabbcbdbcbfe":[{"f_7a0d06a5adfdabfe":[{}]},{"f_7a0d06a5adfdabfe":[{"f_661b4ebfe1fd4f84":{"f_c6ae0608542b5f7c":20}}]}]}},"pending":[{"id":"0","path":["f_c93a83b5787a31ec","f_14c6fabbcbdbcbfe",0,"f_7a0d06a5adfdabfe",0]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"f_661b4ebfe1fd4f84":{"f_c6ae0608542b5f7c":10}}}],"completed":[{"id":"0"}]}
    g_b1002edc1deac73b: {f_c93a83b5787a31ec{f_14c6fabbcbdbcbfe{...on T_fbb829b3e30cef64{f_7a0d06a5adfdabfe{...on T_9916b49e31e27598{f_661b4ebfe1fd4f84{..._s10}} __typename}} ...on T_571d75d50e96de9c{f_7a0d06a5adfdabfe{...on T_1f0128663d339ea7{f_661b4ebfe1fd4f84{..._s10}} __typename}} __typename}}} fragment _s10 on T_500814ecdfc937d2{__typename f_891e20d3d0e58e07}
    g_fb8c7d612a446970: query($representations:[_Any!]!){_entities(representations:$representations){...on T_500814ecdfc937d2{f_c6ae0608542b5f7c}}} {"representations":[{"__typename":"T_500814ecdfc937d2","f_891e20d3d0e58e07":"1"}]}
    g_fb8c7d612a446970: query($representations:[_Any!]!){_entities(representations:$representations){...on T_500814ecdfc937d2{f_c6ae0608542b5f7c}}} {"representations":[{"__typename":"T_500814ecdfc937d2","f_891e20d3d0e58e07":"2"}]}
    "#);
}

// one response key with and without arguments under two union members

fn union_arguments_mocks() -> Value {
    let item = |ty: &str, id: &str| json!({ "__typename": ty, "f_661b4ebfe1fd4f84": { "__typename": "T_500814ecdfc937d2", "f_891e20d3d0e58e07": id } });
    let entity = |id: &str, plain: i64, argued: i64| {
        json!({
            "__typename": "T_500814ecdfc937d2",
            "f_891e20d3d0e58e07": id,
            "f_65c569bec4608171": { "f_36b13dfbb5214d6e": plain },
            "f_65c569bec4608171(a_55980370d4ecd02b: 1476000634)": { "f_36b13dfbb5214d6e": argued }
        })
    };
    json!({
        "g_b1002edc1deac73b": {
            "query": {
                "f_922b319783fe44b3": [item("T_8811f18bde9cd8cb", "1"), item("T_46d0195c96bf5f96", "2")]
            }
        },
        "g_99fac573dbfe4cd7": {
            "entities": [entity("1", 1, 101), entity("2", 2, 102)]
        }
    })
}

#[ntex::test]
/// The copy with arguments is in a deferred fetch of its own, the plain one isn't: each fills
/// only its own union member's objects (`1` for the first item, `102` for the second).
async fn same_key_other_arguments_in_another_deferred_fetch() {
    let setup = start_full(&path("union-arguments"), mocks(union_arguments_mocks()), "").await;
    let run = setup
        .check(
            "query ($d: Boolean) { ... @defer { f_922b319783fe44b3 { ... on T_8811f18bde9cd8cb { f_661b4ebfe1fd4f84 { f_65c569bec4608171 { f_36b13dfbb5214d6e } } } ... on T_46d0195c96bf5f96 { f_661b4ebfe1fd4f84 { ... @defer(if: $d) { f_65c569bec4608171(a_55980370d4ecd02b: 1476000634) { ... @defer { f_36b13dfbb5214d6e } } } } } } } }",
            Some(json!({ "d": false })),
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{},"pending":[{"id":"0","path":[]}],"hasNext":true}
    {"pending":[{"id":"1","path":["f_922b319783fe44b3",1,"f_661b4ebfe1fd4f84","f_65c569bec4608171"]}],"incremental":[{"id":"0","data":{"f_922b319783fe44b3":[{"f_661b4ebfe1fd4f84":{"f_65c569bec4608171":{"f_36b13dfbb5214d6e":1}}},{"f_661b4ebfe1fd4f84":{"f_65c569bec4608171":{}}}]}}],"completed":[{"id":"0"}]}
    {"incremental":[{"id":"1","data":{"f_36b13dfbb5214d6e":102}}],"completed":[{"id":"1"}]}
    g_99fac573dbfe4cd7: query($representations:[_Any!]!){_entities(representations:$representations){...on T_500814ecdfc937d2{f_65c569bec4608171{f_36b13dfbb5214d6e}}}} {"representations":[{"__typename":"T_500814ecdfc937d2","f_891e20d3d0e58e07":"1"}]}
    g_99fac573dbfe4cd7: query($representations:[_Any!]!,$_v0:Int){_entities(representations:$representations){...on T_500814ecdfc937d2{f_65c569bec4608171(a_55980370d4ecd02b:$_v0){f_36b13dfbb5214d6e}}}} {"_v0":1476000634,"representations":[{"__typename":"T_500814ecdfc937d2","f_891e20d3d0e58e07":"2"}]}
    g_b1002edc1deac73b: {f_922b319783fe44b3{...on T_8811f18bde9cd8cb{f_661b4ebfe1fd4f84{..._s5}} ...on T_46d0195c96bf5f96{f_661b4ebfe1fd4f84{..._s5}} __typename}} fragment _s5 on T_500814ecdfc937d2{__typename f_891e20d3d0e58e07}
    "#);
}

// a field written under one union member and deferred under the other

#[ntex::test]
/// The deferred copy's objects get the field from the first part's fetch.
async fn field_plain_under_one_union_member_and_deferred_under_another() {
    let data = json!({
        "a": { "query": { "owner": { "__typename": "Person", "account": { "__typename": "Account", "id": "1" } } } },
        "b": { "entities": [{ "__typename": "Account", "id": "1", "tags": ["x"], "email": "e@x" }] }
    });
    let setup = start_full(&path("union-plain-deferred"), mocks(data), "").await;
    let run = setup
        .check(
            "{ owner { ... on Shop { account { id tags email } } ... on Person { account { id tags ... @defer { email } } } } }",
            None,
        )
        .await;
    assert_snapshot!(run.text, @r#"
    {"data":{"owner":{"account":{"id":"1","tags":["x"]}}},"pending":[{"id":"0","path":["owner","account"]}],"hasNext":true}
    {"incremental":[{"id":"0","data":{"email":"e@x"}}],"completed":[{"id":"0"}]}
    a: {owner{...on Shop{account{..._s5}} ...on Person{account{..._s5}} __typename}} fragment _s5 on Account{id __typename}
    b: query($representations:[_Any!]!){_entities(representations:$representations){...on Account{tags email}}} {"representations":[{"__typename":"Account","id":"1"}]}
    "#);
}
