//! The fused pipeline gives what the passes one after the other give.

use graphql_tools::parser::query::{Definition, OperationDefinition};

use crate::query_planner::ast::normalization::context::NormalizationContext;
use crate::query_planner::ast::normalization::create_normalized_document;
use crate::query_planner::ast::normalization::normalize_operation;
use crate::query_planner::ast::normalization::pipeline::*;
use crate::query_planner::state::supergraph_state::SupergraphState;
use crate::query_planner::utils::parsing::{parse_operation, parse_schema};

/// The passes one after the other, the way normalization ran before they were fused.
fn one_pass_at_a_time(supergraph: &SupergraphState, query: &str) -> String {
    let mut document = parse_operation(query);
    let mut ctx = NormalizationContext {
        supergraph,
        operation_name: None,
        document: &mut document,
        root_types: supergraph.into(),
        subgraph_name: None,
    };
    drop_unused_operations(&mut ctx).unwrap();
    drop_skipped_fields(&mut ctx).unwrap();
    normalize_fields(&mut ctx).unwrap();
    inline_fragment_spreads(&mut ctx).unwrap();
    drop_fragment_definitions(&mut ctx).unwrap();
    flatten_fragments(&mut ctx).unwrap();
    type_expand(&mut ctx).unwrap();
    merge_inline_fragments(&mut ctx).unwrap();
    flatten_matching_object_fragments(&mut ctx).unwrap();
    merge_fields(&mut ctx).unwrap();
    drop_duplicated_fields(&mut ctx).unwrap();
    let operation = document
        .definitions
        .into_iter()
        .find_map(|definition| match definition {
            Definition::Operation(operation) => Some(operation),
            _ => None,
        })
        .unwrap();
    let operation: OperationDefinition<'static, String> = operation;
    create_normalized_document(supergraph, operation, None)
        .unwrap()
        .executable_operation()
        .to_string()
}

fn fused(supergraph: &SupergraphState, query: &str) -> String {
    normalize_operation(supergraph, &parse_operation(query), None)
        .unwrap()
        .executable_operation()
        .to_string()
}

const HEADER: &str = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
{
  query: Query
}
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
scalar join__FieldSet
scalar link__Import
enum link__Purpose { SECURITY EXECUTION }
enum join__Graph {
  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")
}
"#;

/// `Parent.child` is a `Child`, `A.child` only an `X`. `B.child` is external in `b`, so
/// a selection of `child` on a `Parent` is expanded to each object.
const NARROWED: &str = r#"
interface Child @join__type(graph: A) @join__type(graph: B) { id: ID! name: String }
type X implements Child @join__implements(graph: A, interface: "Child") @join__implements(graph: B, interface: "Child") @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! name: String }
type Y implements Child @join__implements(graph: A, interface: "Child") @join__implements(graph: B, interface: "Child") @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! name: String }
interface Parent @join__type(graph: A) @join__type(graph: B) { id: ID! child: Child next: Parent }
type A implements Parent @join__implements(graph: A, interface: "Parent") @join__implements(graph: B, interface: "Parent") @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! child: X next: A }
type B implements Parent @join__implements(graph: A, interface: "Parent") @join__implements(graph: B, interface: "Parent") @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! child: Child @join__field(graph: A) @join__field(graph: B, external: true) next: Parent @join__field(graph: A) @join__field(graph: B, external: true) }
type Query @join__type(graph: A) @join__type(graph: B) { parent: Parent parents: [Parent] a: A }
"#;

#[test]
fn narrowed_field_types_normalize_like_one_pass_at_a_time() {
    let schema = parse_schema(&format!("{HEADER}{NARROWED}"));
    let supergraph = SupergraphState::new(&schema);
    for query in [
        "{ parent { child { ... on Y { id } ... on X { name } } } }",
        "{ parent { ...F } parents { ...F } } fragment F on Parent { child { ... on Y { id } ... on X { name } id } }",
        "{ parent { ...F } a { ...F } } fragment F on Parent { child { ... on Y { id } ... on X { name } } }",
        "{ a { ...F } parent { ...F } } fragment F on Parent { child { ... on Y { id } ... on Child { name } } }",
        "{ parent { ... on A { ...F } ...F } } fragment F on Parent { child { ... on Y { id } ... on X { name } } }",
        "{ parent { next { child { ... on X { name } ... on Y { id } } } } }",
        "{ parent { next { next { child { ... on X { name } } } } } }",
        "{ parent { ...N } parents { next { ...N } } a { ...N } } fragment N on Parent { next { ...C next { ...C } } ...C } fragment C on Parent { child { ... on X { name } ... on Child { id } } }",
        "query ($if: Boolean!) { parent { ...C @include(if: $if) next { ...C } } a { next { ...C } } } fragment C on Parent { child { ... on X { name } ... on Y { id } } }",
        "{ parent { child { id } child { ... on X { name } } } a { child { id } } }",
        "{ parent { c1: child { ... on X { name } } c2: child { ... on X { name } } } parents { c1: child { ... on X { name } } } }",
        "{ a { next { next { child { ... on X { name } } } } } parent { ... on A { next { child { ... on X { name } } } } } }",
    ] {
        assert_eq!(
            fused(&supergraph, query),
            one_pass_at_a_time(&supergraph, query),
            "{query}"
        );
    }
}

/// The big operations of the benchmarks, which reuse fragments a lot.
#[test]
fn fixture_operations_normalize_like_one_pass_at_a_time() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture");
    for (supergraph, operations) in [
        ("bfg", &["operation-1", "operation-2"][..]),
        // query-1 and mutation-1 match too, they take long through the passes one at a time
        ("wfg", &["query-2"][..]),
        ("heavy-query", &["operation"][..]),
        ("abstract-many-subgraphs", &["operation"][..]),
        ("grafbase-many-plans", &["operation"][..]),
    ] {
        let dir = fixture.join(supergraph);
        let schema =
            parse_schema(&std::fs::read_to_string(dir.join("supergraph.graphql")).unwrap());
        let state = SupergraphState::new(&schema);
        for operation in operations {
            let query = std::fs::read_to_string(dir.join(format!("{operation}.graphql"))).unwrap();
            assert!(
                fused(&state, &query) == one_pass_at_a_time(&state, &query),
                "{supergraph}/{operation}"
            );
        }
    }
}

/// A chain of fields in a fragment spread twice keeps one converted copy of the chain, not one
/// at every level of it.
#[test]
fn converted_copies_kept_grow_with_the_chain_not_its_square() {
    let schema = parse_schema("type T { id: ID next: T } type Query { a: T b: T }");
    let supergraph = SupergraphState::new(&schema);
    let depth = 48;
    let chain = format!("{}id{}", "next { ".repeat(depth), " }".repeat(depth));
    let query = format!("{{ a {{ ...F }} b {{ ...F }} }} fragment F on T {{ {chain} }}");
    let mut document = parse_operation(&query);
    let mut kept = super::normalize_document(&supergraph, &mut document, None, None, None).unwrap();
    let Some(Definition::Operation(mut operation)) = document.definitions.into_iter().next() else {
        panic!("no operation");
    };
    let items = std::mem::take(&mut super::operation_selection_set(&mut operation).items);
    let converted = kept.convert(items, Some("Query"), &supergraph);

    // both copies of the chain in the operation
    assert!(converted.to_string().matches("id").count() == 2);
    // a chain of 48 fields and its leaf, kept once (it was 1176 items, a copy at each level)
    assert!(kept.kept_items() <= depth + 2, "{}", kept.kept_items());
}
