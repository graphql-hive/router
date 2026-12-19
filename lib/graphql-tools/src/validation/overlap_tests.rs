// The overlap documents of the old per-rule tests (graphql-js ports), plus abstract and
// nested cases: the quick check must give the same errors as the pairwise walk alone.
use super::overlap::{PAIRWISE_ONLY, QUICK_CLEARED};
use crate::sdl;

const TEST_SCHEMA: &str = "
interface Mammal {
  mother: Mammal
  father: Mammal
}
interface Pet {
  name(surname: Boolean): String
}
interface Canine implements Mammal {
  name(surname: Boolean): String
  mother: Canine
  father: Canine
}
enum DogCommand {
  SIT
  HEEL
  DOWN
}
type Dog implements Pet & Mammal & Canine {
  name(surname: Boolean): String
  nickname: String
  barkVolume: Int
  barks: Boolean
  doesKnowCommand(dogCommand: DogCommand): Boolean
  isHouseTrained(atOtherHomes: Boolean = true): Boolean
  isAtLocation(x: Int, y: Int): Boolean
  mother: Dog
  father: Dog
}
type Cat implements Pet {
  name(surname: Boolean): String
  nickname: String
  meows: Boolean
  meowsVolume: Int
  furColor: FurColor
}
union CatOrDog = Cat | Dog
type Human {
  name(surname: Boolean): String
  pets: [Pet]
  relatives: [Human]
}
enum FurColor {
  BROWN
  BLACK
  TAN
  SPOTTED
  NO_FUR
  UNKNOWN
}
input ComplexInput {
  requiredField: Boolean!
  nonNullField: Boolean! = false
  intField: Int
  stringField: String
  booleanField: Boolean
  stringListField: [String]
}
type ComplicatedArgs {
  # TODO List
  # TODO Coercion
  # TODO NotNulls
  intArgField(intArg: Int): String
  nonNullIntArgField(nonNullIntArg: Int!): String
  stringArgField(stringArg: String): String
  booleanArgField(booleanArg: Boolean): String
  enumArgField(enumArg: FurColor): String
  floatArgField(floatArg: Float): String
  idArgField(idArg: ID): String
  stringListArgField(stringListArg: [String]): String
  stringListNonNullArgField(stringListNonNullArg: [String!]): String
  complexArgField(complexArg: ComplexInput): String
  multipleReqs(req1: Int!, req2: Int!): String
  nonNullFieldWithDefault(arg: Int! = 0): String
  multipleOpts(opt1: Int = 0, opt2: Int = 0): String
  multipleOptAndReq(req1: Int!, req2: Int!, opt1: Int = 0, opt2: Int = 0): String
}
type QueryRoot {
  human(id: ID): Human
  dog: Dog
  cat: Cat
  pet: Pet
  catOrDog: CatOrDog
  complicatedArgs: ComplicatedArgs
}

type SubscriptionRoot {
  fieldB: String
}

type MutationRoot {
  fieldB: String
}

schema {
  subscription: SubscriptionRoot
  mutation: MutationRoot
  query: QueryRoot
}
directive @onField on FIELD
directive @onQuery on QUERY
directive @onMutation on MUTATION
directive @onSubscription on SUBSCRIPTION
directive @onFragmentDefinition on FRAGMENT_DEFINITION
directive @onFragmentSpread on FRAGMENT_SPREAD
directive @onInlineFragment on INLINE_FRAGMENT
directive @testDirective on FIELD | FRAGMENT_DEFINITION

# doesn't work see https://github.com/graphql-rust/graphql-parser/issues/60
# directive @onVariableDefinition on VARIABLE_DEFINITION

directive @repeatable repeatable on FIELD | FRAGMENT_DEFINITION
";

const OVERLAP_SCHEMA: &str = "
interface SomeBox {
  deepBox: SomeBox
  unrelatedField: String
}
type StringBox implements SomeBox {
  scalar: String
  deepBox: StringBox
  unrelatedField: String
  listStringBox: [StringBox]
  stringBox: StringBox
  intBox: IntBox
}
type IntBox implements SomeBox {
  scalar: Int
  deepBox: IntBox
  unrelatedField: String
  listStringBox: [StringBox]
  stringBox: StringBox
  intBox: IntBox
}
interface NonNullStringBox1 {
  scalar: String!
}
type NonNullStringBox1Impl implements SomeBox & NonNullStringBox1 {
  scalar: String!
  unrelatedField: String
  deepBox: SomeBox
}
interface NonNullStringBox2 {
  scalar: String!
}
type NonNullStringBox2Impl implements SomeBox & NonNullStringBox2 {
  scalar: String!
  unrelatedField: String
  deepBox: SomeBox
}
type Connection {
  edges: [Edge]
}
type Edge {
  node: Node
}
type Node {
  id: ID
  name: String
}
type Query {
  someBox: SomeBox
  connection: Connection
}";

pub(super) const CASES: &[(&str, &str, &str)] = &[
    (
        "unique_fields",
        TEST_SCHEMA,
        "fragment uniqueFields on Dog {
          name
          nickname
        }",
    ),
    (
        "identical_fields",
        TEST_SCHEMA,
        "fragment mergeIdenticalFields on Dog {
          name
          name
        }",
    ),
    (
        "identical_fields_with_identical_variables",
        TEST_SCHEMA,
        r#"fragment mergeIdenticalFieldsWithIdenticalArgs on Dog {
          doesKnowCommand(dogCommand: $dogCommand)
          doesKnowCommand(dogCommand: $dogCommand)
        }"#,
    ),
    (
        "identical_fields_with_different_variables",
        TEST_SCHEMA,
        r#"fragment mergeIdenticalFieldsWithIdenticalArgs on Dog {
          doesKnowCommand(dogCommand: $catCommand)
          doesKnowCommand(dogCommand: $dogCommand)
        }"#,
    ),
    (
        "identical_fields_and_identical_args",
        TEST_SCHEMA,
        "fragment mergeIdenticalFieldsWithIdenticalArgs on Dog {
          doesKnowCommand(dogCommand: SIT)
          doesKnowCommand(dogCommand: SIT)
        }",
    ),
    (
        "identical_fields_and_identical_directives",
        TEST_SCHEMA,
        "fragment mergeSameFieldsWithSameDirectives on Dog {
          name @include(if: true)
          name @include(if: true)
        }",
    ),
    (
        "different_args_different_aliases",
        TEST_SCHEMA,
        "fragment differentArgsWithDifferentAliases on Dog {
          knowsSit: doesKnowCommand(dogCommand: SIT)
          knowsDown: doesKnowCommand(dogCommand: DOWN)
        }",
    ),
    (
        "different_directives_different_aliases",
        TEST_SCHEMA,
        "fragment differentDirectivesWithDifferentAliases on Dog {
          nameIfTrue: name @include(if: true)
          nameIfFalse: name @include(if: false)
        }",
    ),
    (
        "different_skip_include_directives",
        TEST_SCHEMA,
        "fragment differentDirectivesWithDifferentAliases on Dog {
          name @include(if: true)
          name @include(if: false)
        }",
    ),
    (
        "same_alias_different_field_target",
        TEST_SCHEMA,
        "fragment sameAliasesWithDifferentFieldTargets on Dog {
          fido: name
          fido: nickname
        }",
    ),
    (
        "same_alias_non_overlapping_field_target",
        TEST_SCHEMA,
        "fragment sameAliasesWithDifferentFieldTargets on Pet {
          ... on Dog {
            name
          }
          ... on Cat {
            name: nickname
          }
        }",
    ),
    (
        "alias_masking_direct_access",
        TEST_SCHEMA,
        "fragment aliasMaskingDirectFieldAccess on Dog {
          name: nickname
          name
        }",
    ),
    (
        "different_args_second_adds",
        TEST_SCHEMA,
        "fragment conflictingArgs on Dog {
          doesKnowCommand
          doesKnowCommand(dogCommand: HEEL)
        }",
    ),
    (
        "different_args_declared_on_first",
        TEST_SCHEMA,
        "fragment conflictingArgs on Dog {
          doesKnowCommand(dogCommand: SIT)
          doesKnowCommand
        }",
    ),
    (
        "different_arg_values",
        TEST_SCHEMA,
        "fragment conflictingArgs on Dog {
          doesKnowCommand(dogCommand: SIT)
          doesKnowCommand(dogCommand: HEEL)
        }",
    ),
    (
        "conflicting_arg_names",
        TEST_SCHEMA,
        "fragment conflictingArgs on Dog {
          isAtLocation(x: 0)
          isAtLocation(y: 0)
        }",
    ),
    (
        "allow_different_args_when_possible_with_different_args",
        TEST_SCHEMA,
        "fragment conflictingArgs on Pet {
          ... on Dog {
            name(surname: true)
          }
          ... on Cat {
            name
          }
        }",
    ),
    (
        "conflict_in_fragment_spread",
        TEST_SCHEMA,
        "query {
          ...A
          ...B
        }
        fragment A on Type {
          x: a
        }
        fragment B on Type {
          x: b
        }",
    ),
    (
        "deep_conflict",
        TEST_SCHEMA,
        "{
          field {
            x: a
          }
          field {
            x: b
          }
        }",
    ),
    (
        "report_each_conflict_once",
        TEST_SCHEMA,
        "{
          f1 {
            ...A
            ...B
          }
          f2 {
            ...B
            ...A
          }
          f3 {
            ...A
            ...B
            x: c
          }
        }
        fragment A on Type {
          x: a
        }
        fragment B on Type {
          x: b
        }",
    ),
    (
        "conflicting_return_types_which_potentially_overlap",
        OVERLAP_SCHEMA,
        "{
          someBox {
            ...on IntBox {
              scalar
            }
            ...on NonNullStringBox1 {
              scalar
            }
          }
        }",
    ),
    (
        "compatible_return_shapes_on_different_return_types",
        OVERLAP_SCHEMA,
        "{
          someBox {
            ... on SomeBox {
              deepBox {
                unrelatedField
              }
            }
            ... on StringBox {
              deepBox {
                unrelatedField
              }
            }
          }
        }",
    ),
    (
        "disallows_differing_return_types_despite_no_overlap",
        OVERLAP_SCHEMA,
        "{
          someBox {
            ... on IntBox {
              scalar
            }
            ... on StringBox {
              scalar
            }
          }
        }",
    ),
    (
        "reports_correctly_when_a_non_exclusive_follows_an_exclusive",
        OVERLAP_SCHEMA,
        "{
          someBox {
            ... on IntBox {
              deepBox {
                ...X
              }
            }
          }
          someBox {
            ... on StringBox {
              deepBox {
                ...Y
              }
            }
          }
          memoed: someBox {
            ... on IntBox {
              deepBox {
                ...X
              }
            }
          }
          memoed: someBox {
            ... on StringBox {
              deepBox {
                ...Y
              }
            }
          }
          other: someBox {
            ...X
          }
          other: someBox {
            ...Y
          }
        }
        fragment X on SomeBox {
          scalar
        }
        fragment Y on SomeBox {
          scalar: unrelatedField
        }",
    ),
    (
        "disallows_differing_return_type_nullability_despite_no_overlap",
        OVERLAP_SCHEMA,
        "{
          someBox {
            ... on NonNullStringBox1 {
              scalar
            }
            ... on StringBox {
              scalar
            }
          }
        }",
    ),
    (
        "disallows_differing_return_type_list_despite_no_overlap",
        OVERLAP_SCHEMA,
        "{
          someBox {
            ... on IntBox {
              box: listStringBox {
                scalar
              }
            }
            ... on StringBox {
              box: stringBox {
                scalar
              }
            }
          }
        }",
    ),
    (
        "disallows_differing_subfields",
        OVERLAP_SCHEMA,
        "{
          someBox {
            ... on IntBox {
              box: stringBox {
                val: scalar
                val: unrelatedField
              }
            }
            ... on StringBox {
              box: stringBox {
                val: scalar
              }
            }
          }
        }",
    ),
    (
        "disallows_differing_deep_return_types_despite_no_overlap",
        OVERLAP_SCHEMA,
        "{
          someBox {
            ... on IntBox {
              box: stringBox {
                scalar
              }
            }
            ... on StringBox {
              box: intBox {
                scalar
              }
            }
          }
        }",
    ),
    (
        "allows_non_conflicting_overlapping_types",
        OVERLAP_SCHEMA,
        "{
          someBox {
            ... on IntBox {
              scalar: unrelatedField
            }
            ... on StringBox {
              scalar
            }
          }
        }",
    ),
    (
        "same_wrapped_scalar_return_types",
        OVERLAP_SCHEMA,
        "{
          someBox {
            ...on NonNullStringBox1 {
              scalar
            }
            ...on NonNullStringBox2 {
              scalar
            }
          }
        }",
    ),
    (
        "allows_inline_fragments_without_type_condition",
        OVERLAP_SCHEMA,
        "{
          a
          ... {
            a
          }
        }",
    ),
    (
        "compares_deep_types_including_list",
        OVERLAP_SCHEMA,
        "{
          connection {
            ...edgeID
            edges {
              node {
                id: name
              }
            }
          }
        }
        fragment edgeID on Connection {
          edges {
            node {
              id
            }
          }
        }",
    ),
    (
        "ignores_unknown_types",
        OVERLAP_SCHEMA,
        "{
          someBox {
            ...on UnknownType {
              scalar
            }
            ...on NonNullStringBox2 {
              scalar
            }
          }
        }",
    ),
    (
        "does_not_infinite_loop_on_recursive_fragment",
        TEST_SCHEMA,
        "fragment fragA on Human { name, relatives { name, ...fragA } }",
    ),
    (
        "does_not_infinite_loop_on_immediately_recursive_fragment",
        TEST_SCHEMA,
        "fragment fragA on Human { name, ...fragA }",
    ),
    (
        "does_not_infinite_loop_on_transitively_recursive_fragment",
        TEST_SCHEMA,
        "
        fragment fragA on Human { name, ...fragB }
        fragment fragB on Human { name, ...fragC }
        fragment fragC on Human { name, ...fragA }
      ",
    ),
    (
        "finds_invalid_case_even_with_immediately_recursive_fragment",
        TEST_SCHEMA,
        "
        fragment sameAliasesWithDifferentFieldTargets on Dog {
          ...sameAliasesWithDifferentFieldTargets
          fido: name
          fido: nickname
        }
      ",
    ),
    (
        "ignores_unknown_fragments",
        TEST_SCHEMA,
        "{ dog ...UnknownFragment }",
    ),
    (
        "does_not_infinite_loop_on_recursive_fragment_with_a_field_named_after_fragment",
        TEST_SCHEMA,
        "fragment fragA on Human { fragA, ...fragA }",
    ),
    (
        "does_not_infinite_loop_on_recursive_fragments_separated_by_fields",
        TEST_SCHEMA,
        "{ ...fragA }
        fragment fragA on Human { ...fragB }
        fragment fragB on Human { name, ...fragA }",
    ),
    (
        "deep_conflict_with_multiple_issues",
        TEST_SCHEMA,
        "{
          field {
            x: a
            y: b
          }
          field {
            x: b
            y: a
          }
        }",
    ),
    (
        "very_deep_conflict",
        TEST_SCHEMA,
        "{
          field {
            deepField {
              x: a
            }
          }
          field {
            deepField {
              x: b
            }
          }
        }",
    ),
    (
        "reports_deep_conflict_to_nearest_common_ancestor",
        TEST_SCHEMA,
        "{
          field {
            x: a
          }
          field {
            ...F
          }
        }
        fragment F on Type {
          x: b
        }",
    ),
    (
        "reports_deep_conflict_to_nearest_common_ancestor_in_fragments",
        TEST_SCHEMA,
        "{
          field {
            ...F
          }
          field {
            ...G
          }
        }
        fragment F on Type {
          x: a
        }
        fragment G on Type {
          x: b
        }",
    ),
    (
        "reports_deep_conflict_in_nested_fragments",
        TEST_SCHEMA,
        "{
          field {
            ...F
          }
          field {
            x: b
          }
        }
        fragment F on Type {
          x: a
        }",
    ),
    (
        "reports_deep_conflict_after_nested_fragments",
        TEST_SCHEMA,
        "{
          field {
            x: a
          }
          ...F
        }
        fragment F on Type {
          field {
            x: b
          }
        }",
    ),
    (
        "finds_invalid_cases_even_with_field_named_after_fragment",
        TEST_SCHEMA,
        "fragment fragA on Type {
          fragA,
          ...fragA,
          x: a,
          x: b
        }",
    ),
    (
        "allows_different_order_of_args",
        "
      type Query {
        f: Type
      }
      type Type {
        f(a: Int, b: Int): Int
      }
    ",
        "{ f { f(a: 1, b: 2) } f { f(b: 2, a: 1) } }",
    ),
    (
        "allows_different_order_of_input_object_fields_in_arg_values",
        "
      type Query {
        f(order: Input): String
      }
      input Input {
        a: Int
        b: Int
      }
    ",
        "{ f(order: {a: 1, b: 2}) f(order: {b: 2, a: 1}) }",
    ),
    (
        "works_for_field_names_that_are_js_keywords",
        "
      type Query {
        null: String
        true: String
        false: String
      }
    ",
        "{ null true false }",
    ),
];

const ABSTRACT: &str = "
interface Node { id: ID child: Node }
union U = A | B
type A implements Node { id: ID x: Int y: String child: Node a: A f(x: Int, y: Int): Int }
type B implements Node { id: ID x: String y: String child: Node b: B f(x: Int, y: Int): Int }
type Query { node: Node u: U a: A b: B }
";

const ABSTRACT_CASES: &[&str] = &[
    "{ u { ... on A { x } ... on B { x } } }",
    "{ u { ... on A { y } ... on B { y } } }",
    "{ u { ... on A { v: x } ... on B { v: y } } }",
    "{ node { ... on A { k: id } ... on B { k: child { id } } } }",
    "{ node { id ... on A { id: x } } }",
    "{ node { child { id } ... on A { child { id: x } } } }",
    "{ node { ... on A { child { ... on A { z: x } } } ... on B { child { ... on A { z: y } } } } }",
    "{ node { ... on A { child { ... on A { z: x } } } ... on B { child { ... on A { z: x } } } } }",
    "{ node { ... on A { child { ... on A { z: x } } } ... on B { child { ... on A { z: id } } } } }",
    "{ node { ... on A { k: a { id } } ... on B { k: b { id } } } }",
    "{ node { ... on A { a { w: x } } ... on B { b { w: y } } } }",
    "{ node { child { id } ... on A { child { id } } ... on B { child { id } } } }",
    "{ node { child { id } ... on A { child { id } } ... on B { child { id: x } } } }",
    "{ node { ...F ...G } } fragment F on A { v: x } fragment G on B { v: y }",
    "{ node { ...F ...G } } fragment F on A { v: x } fragment G on B { v: x }",
    "{ node { ...F ...G } } fragment F on A { v: y } fragment G on B { v: y }",
    "{ node { ...F ...F } } fragment F on A { v: y a { v: x } }",
    "{ a { ...F } } fragment F on A { a { ...F } }",
    "{ a { ...Nope } }",
    "{ a { f(x: 1) f(x: 2) } }",
    "{ a { f(x: 1) f(x: 1) } }",
    "{ a { f(x: 1, y: 2) f(y: 2, x: 1) } }",
    "{ a { f(x: 1, x: 2) f(x: 1, x: 2) } }",
    "{ a { f(x: 1, x: 2) f(x: 2, x: 1) } }",
    "{ a { x } a { x: y } }",
    "{ node { ... on Node { id } ... on A { id } } }",
    "{ node { ... on Node { id: child { id } } ... on A { id } } }",
    "{ u { ... on Node { k: id } ... on A { k: x } } }",
    "{ u { ... on Node { k: id } ... on A { k: id } ... on B { k: id } } }",
    "{ u { ... on Node { c: child { id } } ... on A { c: child { id } } ... on B { c: child { id: x } } } }",
    "{ node { ... on A { c: a { x } } } a { c: a { x: y } } }",
    "{ node { ... on Missing { x } ... on A { x } } }",
    "{ node { ... { id } id: child { id } } }",
    "{ zz { x } zz { y } }",
];

/// every error, with the quick check or without it
fn errors(sdl_text: &str, query: &str, pairwise: bool) -> Vec<(String, Vec<(usize, usize)>)> {
    let ast = sdl::parse(sdl_text).unwrap();
    let schema = super::Schema::new(&ast);
    let Ok(doc) = super::parse(query) else {
        return Vec::new();
    };
    PAIRWISE_ONLY.with(|x| x.set(pairwise));
    let out = super::validate(&schema, &doc, &Default::default());
    PAIRWISE_ONLY.with(|x| x.set(false));
    out.into_iter().map(|e| (e.message, e.locations)).collect()
}

fn same_both_ways(sdl_text: &str, query: &str) -> bool {
    let quick = errors(sdl_text, query, false);
    let pairwise = errors(sdl_text, query, true);
    assert_eq!(quick, pairwise, "{query}");
    pairwise.iter().any(|(m, _)| m.contains("conflict because"))
}

#[test]
fn quick_check_matches_the_pairwise_walk() {
    let mut conflicts = 0;
    for (_, sdl_text, query) in CASES {
        conflicts += same_both_ways(sdl_text, query) as usize;
    }
    for query in ABSTRACT_CASES {
        conflicts += same_both_ways(ABSTRACT, query) as usize;
    }
    // both kinds are in there
    assert!(conflicts > 20, "{conflicts}");
}

/// Random operations over the abstract schema: same errors either way
#[test]
fn quick_check_matches_on_random_operations() {
    let mut seed: u64 = 0x2545F4914F6CDD1D;
    let mut next = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    fn set(next: &mut dyn FnMut(u64) -> u64, depth: u32, out: &mut String) {
        const FIELDS: &[&str] = &["id", "x", "y", "child", "a", "b", "f(x: 1)", "f(x: 2)"];
        const ALIASES: &[&str] = &["", "", "", "k: ", "v: ", "id: ", "x: "];
        const CONDS: &[&str] = &["A", "B", "Node", "U", ""];
        out.push_str("{ ");
        for _ in 0..1 + next(4) {
            if next(4) == 0 {
                let c = CONDS[next(CONDS.len() as u64) as usize];
                out.push_str("... ");
                if !c.is_empty() {
                    out.push_str("on ");
                    out.push_str(c);
                }
                out.push(' ');
                set(next, depth, out);
                continue;
            }
            out.push_str(ALIASES[next(ALIASES.len() as u64) as usize]);
            let f = FIELDS[next(FIELDS.len() as u64) as usize];
            out.push_str(f);
            out.push(' ');
            if depth > 0 && matches!(f, "child" | "a" | "b") {
                set(next, depth - 1, out);
            }
        }
        out.push_str("} ");
    }
    let mut conflicts = 0;
    let mut clean = 0;
    for _ in 0..1500 {
        let mut q = String::from("{ ");
        for root in ["node", "u", "a", "node"] {
            if next(2) == 0 {
                q.push_str(if next(3) == 0 { "r: " } else { "" });
                q.push_str(root);
                q.push(' ');
                set(&mut next, 3, &mut q);
            }
        }
        q.push('}');
        let before = QUICK_CLEARED.with(|x| x.get());
        let conflict = same_both_ways(ABSTRACT, &q);
        conflicts += conflict as usize;
        // a clean operation is cleared by the quick check alone
        if !conflict && super::parse(&q).is_ok() {
            clean += 1;
            assert!(QUICK_CLEARED.with(|x| x.get()) > before, "{q}");
        }
    }
    assert!(conflicts > 100 && clean > 100, "{conflicts} {clean}");
}
