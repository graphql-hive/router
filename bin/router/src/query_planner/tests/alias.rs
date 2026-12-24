use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

/// A client alias can occupy the planner's usual internal alias name. The planner must choose
/// another wire key rather than produce duplicate response keys in the subgraph operation.
#[test]
fn client_alias_named_internal_type_mismatch() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          i {
            _internal_qp_alias_0: __typename
            ... on TypeA { strField }
            ... on TypeB { strField }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mismatch-mix.supergraph.graphql", document)?;

    assert!(
        !format!("{query_plan}").contains("_internal_qp_alias_0: strField"),
        "{query_plan}"
    );
    Ok(())
}

/// The internal alias collision also occurs when an entity fetch needs another argumented
/// field for `@requires`.
#[test]
fn client_alias_named_internal_requires() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          things {
            _internal_qp_alias_0: id
            price(currency: "GBP")
            ... on Cat { eur }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-alias-entity-interface.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{query_plan}"), @r#"
    fetches
      fetch               after
      [0] shop            -
      [1] pricing         [0]

    [0] shop
      out
        {
          things {
            _internal_qp_alias_0: id
            price(currency: "GBP")
            ... on Cat { __typename id price_1486c2a1: price(currency: "EUR") }
            __typename
          }
        }

    [1] pricing   after [0]
      merge
        things.@
      in
        ... on Cat { __typename id price_1486c2a1: price(currency: "EUR") }
      out
        ... on Cat { eur }
    "#);
    Ok(())
}

/// The client uses `id` for a price, and the planner needs the real `id` there as the key for
/// `shop`. The key gets a key of its own, and `shop` reads it back as `id`.
#[test]
fn client_alias_named_like_a_key_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(r#"{ things { id: price(currency: "USD") } }"#);
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-alias-entity-calls.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{query_plan}"), @r#"
    fetches
      fetch               after
      [0] catalog         -
      [1] shop            [0]

    [0] catalog
      out
        { things { __typename id_811c9dc5: id } }

    [1] shop   after [0]
      merge
        things.@
      in
        ... on Thing { __typename id_811c9dc5: id }
      out
        ... on Thing { id: price(currency: "USD") }
    "#);
    Ok(())
}

/// Same as above, with the entity call behind `@include`. It merges into the root fetch, and
/// its representation has to go in as the key it's written under, not as a field of that name.
/// The `b` call for the `name` that `aName` needs goes into the `b` call for `id: name`, under
/// `... on User @include(if: $x)`, as that one goes out anyway.
#[test]
fn client_alias_named_like_a_key_field_under_a_condition() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document =
        parse_operation(r#"query ($x: Boolean!) { userInA { id: name aName @include(if: $x) } }"#);
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/override_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{query_plan}"), @r"
    variables
      $x: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               [0], [1]

    [0] a
      out
        {
          userInA {
            __typename
            id_811c9dc5: id
            ... on User @include(if: $x) { __typename id_811c9dc5: id }
          }
        }
      vars
        $x

    [1] b   after [0]
      merge
        userInA
      in
        ... on User { __typename id_811c9dc5: id }
      out
        ... on User { id: name ... on User @include(if: $x) { name } }
      vars
        $x

    [2] a   after [0], [1]
      merge
        userInA
      in
        ... on User { __typename id_811c9dc5: id name }
      out
        ... on User { aName @include(if: $x) }
      vars
        $x
    ");
    Ok(())
}

/// `[Item]` on `Box` and `Item` on `Bag` cannot share one response key in the subgraph
/// operation; the mismatched shape needs its own key and a response rewrite.
#[test]
fn composite_list_shape_mismatch_gets_wire_key() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          things {
            ... on Box { items { name } }
            ... on Bag { items { name } }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/adversarial/shape-mismatch.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{query_plan}"), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          things {
            ... on Box { items__Box: items { ..._s5 } }
            ... on Bag { items { ..._s5 } }
            __typename
          }
        }
        fragment _s5 on Item { name }
    ");
    Ok(())
}

// In this test, we can checking for a conflict that could happen on interface.
// The "samePriceProduct" field is selected on the interface, and then explicitly on "... on Book", but since it's a composite
// type, we don't have a mismatch, so no aliasing is needed.
#[test]
fn circular_reference_interface() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          product {
            __typename
            samePriceProduct {
              __typename
              ... on Book {
                id
              }
              samePriceProduct {
                __typename
                ... on Book {
                  id
                }
              }
            }
            ... on Book {
              __typename
              id
              price
              samePriceProduct {
                id
                price
              }
            }
          }
        }
"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/circular-reference-interface.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          product {
            __typename
            samePriceProduct { ... on Book { __typename id samePriceProduct { __typename id } } }
            ... on Book { __typename id samePriceProduct { id price } }
          }
        }

    [1] b   after [0]
      merge
        product
      in
        ... on Book { __typename id }
      out
        ... on Book { price }
    ");

    Ok(())
}

// In this test, we will end up with a conflict between the type of strField in TypeA and TypeB.
// This will fail in a GraphQL engine with this error:
// GraphQLError: Fields "strField" conflict because they return conflicting types "[String]" and "String". Use different aliases on the fields to fetch both if this was intentional.
#[test]
fn conflict_list_type_in_interface() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
            i {
                ... on TypeA {
                    strField # String
                }
                ... on TypeB {
                    strField # [String]
                }
            }
        }
"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mismatch-mix.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { i { ... on TypeA { strField } ... on TypeB { strField__TypeB: strField } __typename } }
    ");

    Ok(())
}

#[test]
fn multiple_mismtaches_same_level() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
            i {
                ... on TypeA {
                    strField # String
                    strField2 # String
                }
                ... on TypeB {
                    strField # [String]
                    strField2 # [String]
                }
            }
        }
"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mismatch-mix.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          i {
            ... on TypeA { strField strField2 }
            ... on TypeB { strField__TypeB: strField strField2__TypeB: strField2 }
            __typename
          }
        }
    ");

    Ok(())
}

#[test]
fn aliasing_both_parent_and_leaf() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
            query {
              allProducts: products {
                price {
                  pricing: amount
                  currency
                }
                available: isAvailable
              }
            }"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/testing.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] store           -
      [1] info            [0]
      [2] cost            [0], [1]

    [0] store
      out
        { allProducts: products { __typename id } }

    [1] info   after [0]
      merge
        allProducts
      in
        ... on Product { __typename id }
      out
        ... on Product { available: isAvailable uuid }

    [2] cost   after [0], [1]
      merge
        allProducts
      in
        ... on Product { __typename uuid }
      out
        ... on Product { price { pricing: amount currency } }
    ");

    Ok(())
}

#[test]
/// Supergraph:
///   - User.id: ID (in one subgraph it's `ID`, in the other it's `ID!`)
///   - Admin.id: ID (in both subgraphs)
///
/// GraphQL has rules for nullability compatibility, and because the "final" type of User.id is nullable ID,
/// but the subgraph schema has it non-nullable, we hit an issue.
/// In the Query Planner, we need to make sure this colision is detected and prevented.
/// The cheapest solution to the problem is to alias conflicting fields and unwrap the alias from the result.
fn simple_mismatch_between_union_fields() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          users {
            id
            name
          }
          accounts {
            ... on User {
              id
              name
            }
            ... on Admin {
              id
              name
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/child-type-mismatch.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               -
      [2] b               [0]

    [0] a
      out
        { users { id __typename } }

    [1] b
      out
        { accounts { ... on User { id__User: id name } ... on Admin { id name } __typename } }

    [2] b   after [0]
      merge
        users.@
      in
        ... on User { __typename id }
      out
        ... on User { name }
    ");

    Ok(())
}

#[test]
fn nested_internal_mismatch_between_fields() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query NestedInternalAlias {
          users {
            id
            name
          }
          accounts {
            ... on User {
              id
              name
              similarAccounts {
                ... on User {
                  id
                  name
                }
                ... on Admin {
                  id
                  name
                }
              }
            }
            ... on Admin {
              id
              name
              similarAccounts {
                ... on User {
                  id
                  name
                }
                ... on Admin {
                  id
                  name
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/child-type-mismatch.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               -
      [2] b               [0]

    [0] a
      out
        { users { id __typename } }

    [1] b
      out
        {
          accounts {
            ... on User { id__User: id name similarAccounts { ..._s18 } }
            ... on Admin { id name similarAccounts { ..._s18 } }
            __typename
          }
        }
        fragment _s18 on Account {
          ... on User { id__User: id name }
          ... on Admin { id name }
          __typename
        }

    [2] b   after [0]
      merge
        users.@
      in
        ... on User { __typename id }
      out
        ... on User { name }
    ");

    Ok(())
}

#[test]
fn deeply_nested_internal_mismatch_between_fields() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query DeeplyNestedInternalAlias {
          users {
            id
            name
          }
          accounts {
            ... on User {
              id
              name
              similarAccounts {
                ... on User {
                  id
                  name
                  similarAccounts {
                    ... on User {
                      id
                      name
                    }
                    ... on Admin {
                      id
                      name
                    }
                  }
                }
                ... on Admin {
                  id
                  name
                  similarAccounts {
                    ... on User {
                      id
                      name
                    }
                    ... on Admin {
                      id
                      name
                    }
                  }
                }
              }
            }
            ... on Admin {
              id
              name
              similarAccounts {
                ... on User {
                  id
                  name
                  similarAccounts {
                    ... on User {
                      id
                      name
                    }
                    ... on Admin {
                      id
                      name
                    }
                  }
                }
                ... on Admin {
                  id
                  name
                  similarAccounts {
                    ... on User {
                      id
                      name
                    }
                    ... on Admin {
                      id
                      name
                    }
                  }
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/child-type-mismatch.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               -
      [2] b               [0]

    [0] a
      out
        { users { id __typename } }

    [1] b
      out
        {
          accounts {
            ... on User { id__User: id name similarAccounts { ..._s18 } }
            ... on Admin { id name similarAccounts { ..._s18 } }
            __typename
          }
        }
        fragment _s18 on Account {
          ... on User { id__User: id name similarAccounts { ..._s23 } }
          ... on Admin { id name similarAccounts { ..._s23 } }
          __typename
        }
        fragment _s23 on Account {
          ... on User { id__User: id name }
          ... on Admin { id name }
          __typename
        }

    [2] b   after [0]
      merge
        users.@
      in
        ... on User { __typename id }
      out
        ... on User { name }
    ");

    Ok(())
}

#[test]
fn deeply_nested_no_conflicts() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query DeeplyNested {
          accounts {
            ... on User {
              name
              similarAccounts {
                ... on User {
                  name
                  similarAccounts {
                    ... on User {
                      name
                    }
                    ... on Admin {
                      name
                    }
                  }
                }
                ... on Admin {
                  name
                  similarAccounts {
                    ... on User {
                      name
                    }
                    ... on Admin {
                      name
                    }
                  }
                }
              }
            }
            ... on Admin {
              name
              similarAccounts {
                ... on User {
                  name
                  similarAccounts {
                    ... on User {
                      name
                    }
                    ... on Admin {
                      name
                    }
                  }
                }
                ... on Admin {
                  name
                  similarAccounts {
                    ... on User {
                      name
                    }
                    ... on Admin {
                      name
                    }
                  }
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/child-type-mismatch.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        {
          accounts {
            ... on User { name similarAccounts { ..._s6 } }
            ... on Admin { name similarAccounts { ..._s6 } }
            __typename
          }
        }
        fragment _s6 on Account {
          ... on User { name similarAccounts { ..._s10 } }
          ... on Admin { name similarAccounts { ..._s10 } }
          __typename
        }
        fragment _s10 on Account { ... on User { name } ... on Admin { name } __typename }
    ");

    Ok(())
}

#[test]
fn multi_enum_mismatch_across_fragments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
           query GetAllTypesWithConflictingField {
                getTypes {
                    id
                    identifier
                    code
                    metadata {
                        value
                        unit
                    }
                    ... on TypeA {
                        field # maps to EnumA
                    }
                    ... on TypeB {
                        typeBField: field # maps to EnumB
                    }
                    ... on TypeC {
                        typeCField: field # maps to EnumC
                    }
                    ... on TypeD {
                        typeDField: field # maps to EnumD
                    }
                }
            }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/mismatch-mix-enum-scalar.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] service         -

    [0] service
      out
        {
          getTypes {
            id
            identifier
            code
            metadata { value unit }
            ... on TypeA { field }
            ... on TypeB { typeBField: field }
            ... on TypeC { typeCField: field }
            ... on TypeD { typeDField: field }
            __typename
          }
        }
    ");

    Ok(())
}

#[test]
fn multi_scalar_mismatch_across_fragments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
           query GetAllTypesWithConflictingField {
                getTypes {
                    id
                    identifier
                    code
                    metadata {
                        value
                        unit
                    }
                    ... on TypeA {
                        isScalar # is a Int
                    }
                    ... on TypeB {
                        scalarB: isScalar # is a Boolean
                    }
                    ... on TypeC {
                        scalarC: isScalar # is a Float
                    }
                    ... on TypeD {
                        scalarD: isScalar # is a Int
                    }
                }
            }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/mismatch-mix-enum-scalar.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] service         -

    [0] service
      out
        {
          getTypes {
            id
            identifier
            code
            metadata { value unit }
            ... on TypeA { isScalar }
            ... on TypeB { scalarB: isScalar }
            ... on TypeC { scalarC: isScalar }
            ... on TypeD { scalarD: isScalar }
            __typename
          }
        }
    ");

    Ok(())
}

#[test]
fn conflict_list_type_in_interface_preserves_client_alias() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
            i {
                ... on TypeA {
                    clientStrFieldA: strField # [String]
                }
                ... on TypeB {
                    clientStrFieldB: strField # String
                }
            }
        }
"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mismatch-mix.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          i {
            ... on TypeA { clientStrFieldA: strField }
            ... on TypeB { clientStrFieldB: strField }
            __typename
          }
        }
    ");

    Ok(())
}

#[test]
fn conflict_list_type_in_interface_with_distinct_response_keys() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
            i {
                ... on TypeA {
                    typeAField: strField # [String]
                }
                ... on TypeB {
                    typeBField: strField # String
                }
            }
        }
"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mismatch-mix.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { i { ... on TypeA { typeAField: strField } ... on TypeB { typeBField: strField } __typename } }
    ");

    Ok(())
}

/// `isScalar` is `Int` on `TypeA`, `Boolean` on `TypeB` and `Float` on `TypeC`. The last two
/// each need a key of their own, and not the same one, `Boolean` and `Float` can't share a key
/// either.
#[test]
fn mismatch_aliases_unique_across_sibling_fragments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          getTypes {
            ... on TypeA { isScalar }
            ... on TypeB { isScalar }
            ... on TypeC { isScalar }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/mismatch-mix-enum-scalar.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] service         -

    [0] service
      out
        {
          getTypes {
            ... on TypeA { isScalar }
            ... on TypeB { isScalar__TypeB: isScalar }
            ... on TypeC { isScalar__TypeC: isScalar }
            __typename
          }
        }
    ");

    Ok(())
}

/// Two `@requires` reach `f_3406a93f0ac0ea27` under two union members, `Int!` on one and `Int`
/// on the other, two fields below where the required fields start. Each gets an alias per
/// type, like the aliased parent above them: unaliased, the subgraph rejects the request.
#[test]
fn requires_fields_typed_apart_below_an_aliased_parent() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document =
        parse_operation("{ f_fcd716f2471ed4c4 { f_6ec51188c191d470 f_ebacbb1a62684e4c } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-apart-nested.supergraph.graphql",
        document,
    )?;
    insta::assert_snapshot!(format!("{query_plan}"), @r"
    fetches
      fetch                   after
      [0] g_69bc0c519031e40d  -
      [1] g_a179e18d9f333c83  [0]

    [0] g_69bc0c519031e40d
      out
        {
          f_fcd716f2471ed4c4 {
            ... on T_31311287d0913c95 { f_6ec51188c191d470 f_ebacbb1a62684e4c }
            __typename
            ... on T_a5453ec62ebd000b {
              __typename
              f_891e20d3d0e58e07
              f_1ee88de8d576bf09_811c9dc5_1: f_1ee88de8d576bf09 {
                f_e994408f0d34f0ef {
                  __typename
                  ... on T_481943c11c05ff78 { f_3406a93f0ac0ea27_811c9dc5_3: f_3406a93f0ac0ea27 }
                  ... on T_394399691fe29a45 { f_3406a93f0ac0ea27_811c9dc5_4: f_3406a93f0ac0ea27 }
                }
              }
            }
            ... on T_570869da7aa9dac2 {
              __typename
              f_891e20d3d0e58e07
              f_1ee88de8d576bf09_811c9dc5_2: f_1ee88de8d576bf09 {
                f_e994408f0d34f0ef {
                  __typename
                  ... on T_481943c11c05ff78 { f_3406a93f0ac0ea27_811c9dc5_3: f_3406a93f0ac0ea27 }
                  ... on T_394399691fe29a45 { f_3406a93f0ac0ea27_811c9dc5_4: f_3406a93f0ac0ea27 }
                }
              }
            }
          }
        }

    [1] g_a179e18d9f333c83   after [0]
      merge
        f_fcd716f2471ed4c4.@
      in
        ... on T_a5453ec62ebd000b {
          __typename
          f_891e20d3d0e58e07
          f_1ee88de8d576bf09 {
            f_e994408f0d34f0ef { __typename ... on T_481943c11c05ff78 { f_3406a93f0ac0ea27 } }
          }
          f_1ee88de8d576bf09 {
            f_e994408f0d34f0ef { __typename ... on T_394399691fe29a45 { f_3406a93f0ac0ea27 } }
          }
        }
        ... on T_570869da7aa9dac2 {
          __typename
          f_891e20d3d0e58e07
          f_1ee88de8d576bf09 {
            f_e994408f0d34f0ef { __typename ... on T_481943c11c05ff78 { f_3406a93f0ac0ea27 } }
          }
          f_1ee88de8d576bf09 {
            f_e994408f0d34f0ef { __typename ... on T_394399691fe29a45 { f_3406a93f0ac0ea27 } }
          }
        }
      out
        ... on T_a5453ec62ebd000b { f_6ec51188c191d470 f_ebacbb1a62684e4c }
        ... on T_570869da7aa9dac2 { f_6ec51188c191d470 f_ebacbb1a62684e4c }
    ");
    Ok(())
}

/// `b` types `User.id` as `ID!` and `Admin.id` as `ID`: one needs an alias, also when they come
/// from named fragments, or from two copies of the field they're in
#[test]
fn differently_typed_fields_of_named_fragments_get_an_alias() -> Result<(), Box<dyn Error>> {
    let plan = |accounts: &str| {
        build_query_plan_with_defaults(
            "fixture/tests/child-type-mismatch.supergraph.graphql",
            parse_operation(&format!(
                "{{ {accounts} }} fragment U on User {{ id }} fragment A on Admin {{ id }}"
            )),
        )
    };
    let next_to_each_other = plan("accounts { ...U ...A }")?;
    insta::assert_snapshot!(format!("{next_to_each_other}"), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { accounts { ... on User { id__User: id } ... on Admin { id } __typename } }
    ");
    let in_two_copies = plan("accounts { ...U } accounts { ...A }")?;
    insta::assert_snapshot!(format!("{in_two_copies}"), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { accounts { ... on User { id__User: id } __typename ... on Admin { id } } }
    ");
    let alone = plan("accounts { ...U }")?;
    insta::assert_snapshot!(format!("{alone}"), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { accounts { ... on User { id } __typename } }
    ");
    Ok(())
}
