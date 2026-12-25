use super::testkit::{
    build_query_plan_from_sdl, build_query_plan_with_defaults, read_supergraph,
    read_supergraph_state,
};
use crate::query_planner::state::supergraph_state::SupergraphState;
use crate::query_planner::utils::parsing::parse_operation;
use crate::query_planner::utils::parsing::parse_schema;
use std::error::Error;

#[test]
fn non_null_context_variables_disable_group_aliasing() -> Result<(), Box<dyn Error>> {
    use crate::query_planner::planner::plan_nodes::planning::PlanNode;

    // a non-null contextual argument only composes with a `__typename` selection
    for (fixture, query, expected_limit) in [
        ("context-basic", "{ users { txs { amount } } }", usize::MAX),
        (
            "context-non-null",
            "{ viewer { ... on User { txs { amount } } } }",
            1,
        ),
    ] {
        let plan = build_query_plan_with_defaults(
            &format!("fixture/tests/{fixture}.supergraph.graphql"),
            parse_operation(query),
        )?;
        let Some(PlanNode::Sequence(sequence)) = plan.into_node() else {
            panic!("sequence");
        };
        let Some(PlanNode::Flatten(flatten)) = sequence.nodes.last() else {
            panic!("flatten");
        };
        let PlanNode::Fetch(fetch) = flatten.node.as_ref() else {
            panic!("fetch");
        };
        assert_eq!(
            fetch.operation.operation.max_context_groups(),
            expected_limit
        );
    }
    Ok(())
}

/// The planner compiles a template for every contextual Flatten and BatchFetch, it survives
/// turning the plan into an executable one and cloning it, and what it writes parses.
#[test]
fn contextual_fetches_carry_a_compiled_template() -> Result<(), Box<dyn Error>> {
    use crate::query_planner::{
        ast::operation::SubgraphFetchOperation,
        planner::plan_nodes::{FetchContext, PlanNode},
    };

    fn contextual<'a>(
        node: &'a PlanNode,
        found: &mut Vec<(&'a SubgraphFetchOperation, Vec<String>)>,
    ) {
        match node {
            PlanNode::Fetch(fetch) if !FetchContext::variables(&fetch.context).is_empty() => {
                let variables = FetchContext::group_variables(&fetch.context)
                    .into_iter()
                    .chain(["representations"])
                    .map(str::to_string)
                    .collect();
                found.push((&fetch.operation, variables));
            }
            PlanNode::BatchFetch(batch)
                if batch
                    .entity_batch
                    .aliases
                    .iter()
                    .any(|alias| !FetchContext::variables(&alias.context).is_empty()) =>
            {
                let variables = batch
                    .entity_batch
                    .aliases
                    .iter()
                    .flat_map(|alias| {
                        FetchContext::group_variables(&alias.context)
                            .into_iter()
                            .chain([alias.representations_variable_name.as_str()])
                            .map(str::to_string)
                    })
                    .collect();
                found.push((&batch.operation, variables));
            }
            PlanNode::Sequence(node) => node.nodes.iter().for_each(|node| contextual(node, found)),
            PlanNode::Parallel(node) => node.nodes.iter().for_each(|node| contextual(node, found)),
            PlanNode::Flatten(node) => contextual(&node.node, found),
            _ => {}
        }
    }

    for (fixture, query, batched) in [
        ("context-basic", "{ users { txs { amount } } }", false),
        (
            "context-shared-duck",
            "{ foo { u { field } } bar { u { field } } }",
            true,
        ),
    ] {
        let plan = build_query_plan_with_defaults(
            &format!("fixture/tests/{fixture}.supergraph.graphql"),
            parse_operation(query),
        )?
        .into_executable(&read_supergraph_state(&format!(
            "fixture/tests/{fixture}.supergraph.graphql"
        )));
        // plans are cloned out of the cache
        let plan = plan.clone();
        let mut found = Vec::new();
        contextual(plan.node().unwrap(), &mut found);
        assert!(!found.is_empty(), "{fixture}");
        assert_eq!(
            found
                .iter()
                .any(|(operation, _)| operation.document_str.contains("__batch_reps")),
            batched,
            "{fixture}"
        );
        for (operation, variables) in found {
            let template = operation
                .context_alias_template()
                .unwrap_or_else(|| panic!("no template for {}", operation.document_str));
            let written = template.operation(2);
            graphql_tools::parser::parse_query::<String>(&written.document_str)?;
            for variable in variables {
                for group in 0..2 {
                    assert!(
                        written
                            .document_str
                            .contains(&format!("${variable}_{group}:")),
                        "{variable} in group {group} of {}",
                        written.document_str
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
fn mutation_results_supply_context_in_root_field_order() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(
            r#"mutation { first: updateUser(id: "1") { txs { amount } } second: updateUser(id: "2") { txs { amount } } }"#,
        ),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          mutation {
            first: updateUser(id: "1") {
              __typename
              currency
              txs {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "first.txs.@") {
          Fetch(service: "a") {
            {
              ... on Transaction {
                __typename
                id
              }
            } =>
            ($__context_0:String) {
              ... on Transaction {
                amount(code: $__context_0)
              }
            }
          },
        },
        Fetch(service: "a") {
          mutation {
            second: updateUser(id: "2") {
              __typename
              currency
              txs {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "second.txs.@") {
          Fetch(service: "a") {
            {
              ... on Transaction {
                __typename
                id
              }
            } =>
            ($__context_1:String) {
              ... on Transaction {
                amount(code: $__context_1)
              }
            }
          },
        },
      },
    },
    "#);
    Ok(())
}

#[test]
fn multi_type_fetch_preserves_contexts_from_different_ancestors() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-outer.supergraph.graphql",
        parse_operation("{ outer { user { entries { ... on Transaction { amount } ... on Adjustment { amount } } } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            outer {
              __typename
              code
              user {
                __typename
                currency
                entries {
                  __typename
                  ... on Transaction {
                    __typename
                    id
                  }
                  ... on Adjustment {
                    __typename
                    id
                  }
                }
              }
            }
          }
        },
        Flatten(path: "outer.user.entries.@") {
          Fetch(service: "a") {
            {
              ... on Adjustment {
                __typename
                id
              }
              ... on Transaction {
                __typename
                id
              }
            } =>
            ($__context_1:String,$__context_0:String) {
              ... on Adjustment {
                amount(code: $__context_1)
              }
              ... on Transaction {
                amount(code: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_json_snapshot!(plan, @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "a",
            "operationKind": "query",
            "operation": "{outer{__typename code user{__typename currency entries{__typename ...on Transaction{__typename id} ...on Adjustment{__typename id}}}}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "outer"
              },
              {
                "Field": "user"
              },
              {
                "Field": "entries"
              },
              "@"
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "a",
              "variableUsages": [
                "__context_0",
                "__context_1"
              ],
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!, $__context_1:String, $__context_0:String){_entities(representations: $representations){...on Adjustment{amount(code: $__context_1)} ...on Transaction{amount(code: $__context_0)}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Adjustment",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "id"
                    }
                  ]
                },
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Transaction",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "id"
                    }
                  ]
                }
              ],
              "contextVariables": [
                "__context_1",
                "__context_0"
              ],
              "contextRewrites": [
                {
                  "path": [
                    "Parent",
                    "Parent",
                    {
                      "TypenameEquals": [
                        "Outer"
                      ]
                    },
                    {
                      "Key": "code"
                    }
                  ],
                  "renameKeyTo": "__context_1"
                },
                {
                  "path": [
                    "Parent",
                    {
                      "TypenameEquals": [
                        "User"
                      ]
                    },
                    {
                      "Key": "currency"
                    }
                  ],
                  "renameKeyTo": "__context_0"
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn context_variables_do_not_collide_with_client_variables_or_requires() -> Result<(), Box<dyn Error>>
{
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation("query($__context_0: Int = 2, $__context_1: Boolean!, $__context_3: Int) { users { txs { required(multiplier: $__context_0) @include(if: $__context_1) amount(multiplier: $__context_3) } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            users {
              __typename
              currency
              txs {
                __typename
                id
              }
            }
          }
        },
        Parallel {
          Flatten(path: "users.@.txs.@") {
            Fetch(service: "b", if: $__context_1) {
              {
                ... on Transaction {
                  __typename
                  id
                }
              } =>
              {
                ... on Transaction {
                  base
                }
              }
            },
          },
          Flatten(path: "users.@.txs.@") {
            Fetch(service: "a") {
              {
                ... on Transaction {
                  __typename
                  id
                }
              } =>
              ($__context_3:Int,$__context_4:String) {
                ... on Transaction {
                  amount(code: $__context_4, multiplier: $__context_3)
                }
              }
            },
          },
        },
        Flatten(path: "users.@.txs.@") {
          Fetch(service: "a", if: $__context_1) {
            {
              ... on Transaction {
                __typename
                base
                id
              }
            } =>
            ($__context_0:Int=2,$__context_2:String) {
              ... on Transaction {
                required(code: $__context_2, multiplier: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);
    Ok(())
}

#[test]
fn batch_context_variables_do_not_collide_with_client_variables() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation("query($__context_0: Int!, $__batch_reps_0: Int!) { users { txs { amount(multiplier: $__context_0) } } secondUsers { txs { amount(multiplier: $__batch_reps_0) } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            users {
              ...a
            }
            secondUsers {
              ...a
            }
          }
          fragment a on User {
            __typename
            currency
            txs {
              __typename
              id
            }
          }
        },
        BatchFetch(service: "a") {
          {
            _e0 {
              paths: [
                "secondUsers.@.txs.@"
              ]
              {
                ... on Transaction {
                  __typename
                  id
                }
              }
            }
            _e1 {
              paths: [
                "users.@.txs.@"
              ]
              {
                ... on Transaction {
                  __typename
                  id
                }
              }
            }
          }
          ($__batch_reps_0:Int!,$__context_2:String,$__context_0:Int!,$__context_1:String) {
            _e0: _entities(representations: $__batch_reps_1) {
              ... on Transaction {
                amount(code: $__context_2, multiplier: $__batch_reps_0)
              }
            }
            _e1: _entities(representations: $__batch_reps_2) {
              ... on Transaction {
                amount(code: $__context_1, multiplier: $__context_0)
              }
            }
          }
        },
      },
    },
    "#);
    Ok(())
}

#[test]
fn context_under_conditional_ancestor_fragments() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation("query($skip: Boolean!, $include: Boolean!) { viewer { ... on User @include(if: $include) { txs { fromUnion @skip(if: $skip) } } ... on Other @skip(if: $skip) { txs { fromUnion @include(if: $include) } } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          query ($include:Boolean!,$skip:Boolean!) {
            viewer {
              __typename
              ... on User {
                __typename
                currency @include(if: $include)
                txs @include(if: $include) {
                  ...a
                }
              }
              ... on Other {
                __typename
                currency @skip(if: $skip)
                txs @skip(if: $skip) {
                  ...a
                }
              }
            }
          }
          fragment a on Transaction {
            __typename
            id
          }
        },
        BatchFetch(service: "a") {
          {
            _e0(if: $include && !$skip) {
              paths: [
                "viewer|[Other].txs.@"
              ]
              {
                ... on Transaction {
                  __typename
                  id
                }
              }
            }
            _e1(if: $include && !$skip) {
              paths: [
                "viewer|[User].txs.@"
              ]
              {
                ... on Transaction {
                  __typename
                  id
                }
              }
            }
          }
          ($__context_1:String,$__context_0:String) {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on Transaction {
                fromUnion(code: $__context_1)
              }
            }
            _e1: _entities(representations: $__batch_reps_1) {
              ... on Transaction {
                fromUnion(code: $__context_0)
              }
            }
          }
        },
      },
    },
    "#);
    Ok(())
}

#[test]
fn empty_context_selection_preserves_variable_names() -> Result<(), Box<dyn Error>> {
    let supergraph = read_supergraph("fixture/tests/context-edge-cases.supergraph.graphql")
        .replace(
            "selection: \"{ currency }\"",
            "selection: \"... on Other { currency }\"",
        );
    let plan = build_query_plan_from_sdl(
        &supergraph,
        parse_operation("{ users { txs { amount } } }"),
        Default::default(),
        Default::default(),
    )?;
    let plan = sonic_rs::to_value(
        &plan.into_executable(&SupergraphState::new(&parse_schema(&supergraph))),
    )?;
    let fetch = &plan["node"]["nodes"][1]["node"];
    assert_eq!(sonic_rs::to_string(&fetch["contextRewrites"])?, "[]");
    assert_eq!(
        sonic_rs::to_string(&fetch["contextVariables"])?,
        r#"["__context_0"]"#
    );
    Ok(())
}

#[test]
fn single_subgraph_nearest_ancestor() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ users { txs { amount } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            users {
              __typename
              currency
              txs {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "users.@.txs.@") {
          Fetch(service: "a") {
            {
              ... on Transaction {
                __typename
                id
              }
            } =>
            ($__context_0:String) {
              ... on Transaction {
                amount(code: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_json_snapshot!(query_plan, @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "a",
            "operationKind": "query",
            "operation": "{users{__typename currency txs{__typename id}}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "users"
              },
              "@",
              {
                "Field": "txs"
              },
              "@"
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "a",
              "variableUsages": [
                "__context_0"
              ],
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!, $__context_0:String){_entities(representations: $representations){...on Transaction{amount(code: $__context_0)}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Transaction",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "id"
                    }
                  ]
                }
              ],
              "contextVariables": [
                "__context_0"
              ],
              "contextRewrites": [
                {
                  "path": [
                    "Parent",
                    {
                      "TypenameEquals": [
                        "User"
                      ]
                    },
                    {
                      "Key": "currency"
                    }
                  ],
                  "renameKeyTo": "__context_0"
                }
              ]
            }
          }
        ]
      }
    }
    "#);

    Ok(())
}

#[test]
fn nested_ancestor_picks_nearest() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ users { child { txs { amount } } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            users {
              child {
                __typename
                currency
                txs {
                  __typename
                  id
                }
              }
            }
          }
        },
        Flatten(path: "users.@.child.txs.@") {
          Fetch(service: "a") {
            {
              ... on Transaction {
                __typename
                id
              }
            } =>
            ($__context_0:String) {
              ... on Transaction {
                amount(code: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

#[test]
fn ancestor_through_non_context_wrapper() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ users { wrapper { txs { amount } } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            users {
              __typename
              currency
              wrapper {
                txs {
                  __typename
                  id
                }
              }
            }
          }
        },
        Flatten(path: "users.@.wrapper.txs.@") {
          Fetch(service: "a") {
            {
              ... on Transaction {
                __typename
                id
              }
            } =>
            ($__context_0:String) {
              ... on Transaction {
                amount(code: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

#[test]
fn interface_context() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ account { txs { fromInterface } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            account {
              __typename
              currency
              txs {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "account.txs.@") {
          Fetch(service: "a") {
            {
              ... on Transaction {
                __typename
                id
              }
            } =>
            ($__context_0:String) {
              ... on Transaction {
                fromInterface(code: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);

    insta::assert_json_snapshot!(query_plan, @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "a",
            "operationKind": "query",
            "operation": "{account{__typename currency txs{__typename id}}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "account"
              },
              {
                "Field": "txs"
              },
              "@"
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "a",
              "variableUsages": [
                "__context_0"
              ],
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!, $__context_0:String){_entities(representations: $representations){...on Transaction{fromInterface(code: $__context_0)}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Transaction",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "id"
                    }
                  ]
                }
              ],
              "contextVariables": [
                "__context_0"
              ],
              "contextRewrites": [
                {
                  "path": [
                    "Parent",
                    {
                      "TypenameEquals": [
                        "Account"
                      ]
                    },
                    {
                      "Key": "currency"
                    }
                  ],
                  "renameKeyTo": "__context_0"
                }
              ]
            }
          }
        ]
      }
    }
    "#);

    Ok(())
}

/// The client selects `zone` too, so its own fetch from `b` returns what the context needs, and
/// the fetch made only for the context is dropped. The consumer then reads its context from
/// the client's fetch, and lists that one as its producer: the merges go by that list.
#[test]
fn context_producer_dropped_for_the_clients_fetch_is_replaced() -> Result<(), Box<dyn Error>> {
    use crate::query_planner::{
        ast::normalization::normalize_operation,
        graph::{edge::PlannerOverrideContext, Graph},
        planner::{
            best::find_best_combination, fetch::fetch_graph::build_fetch_graph_from_query_tree,
            walker::walk_operation, QueryPlannerOptions,
        },
        utils::cancellation::CancellationToken,
    };

    let schema = parse_schema(&read_supergraph(
        "fixture/tests/context-remote-producer.supergraph.graphql",
    ));
    let state = SupergraphState::new(&schema);
    let graph = Graph::graph_from_supergraph_state(&state)?;
    for query in [
        "{ departure { ticket { number fare { cents } } } }",
        "{ departure { zone ticket { number fare { cents } } } }",
    ] {
        let operation = normalize_operation(&state, &parse_operation(query), None)?.operation;
        let overrides = PlannerOverrideContext::default();
        let token = CancellationToken::new();
        let paths = walk_operation(&graph, &state, &overrides, &operation, &token, None)?;
        let tree = find_best_combination(&graph, paths, &token)?;
        let fetch_graph = build_fetch_graph_from_query_tree(
            &graph,
            &state,
            &overrides,
            tree,
            &operation,
            &QueryPlannerOptions::default(),
            &token,
        )?;
        let ids: Vec<_> = fetch_graph.all_nodes().map(|(_, step)| step.id).collect();
        let producers: Vec<_> = fetch_graph
            .all_nodes()
            .flat_map(|(_, step)| step.context_producers.iter().copied())
            .collect();
        assert_eq!(producers.len(), 1, "{query}: one producer");
        assert!(
            producers.iter().all(|id| ids.contains(id)),
            "{query}: producers {producers:?} not all in {ids:?}"
        );
    }

    Ok(())
}

#[test]
fn remote_context_producer_precedes_consumer() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-remote-producer.supergraph.graphql",
        parse_operation("{ departure { ticket { number fare { cents } } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            departure {
              __typename
              code
              ticket {
                __typename
                number
              }
            }
          }
        },
        Flatten(path: "departure") {
          Fetch(service: "b") {
            {
              ... on Departure {
                __typename
                code
              }
            } =>
            {
              ... on Departure {
                zone
              }
            }
          },
        },
        Flatten(path: "departure.ticket") {
          Fetch(service: "a") {
            {
              ... on Ticket {
                __typename
                number
              }
            } =>
            ($__context_0:String) {
              ... on Ticket {
                fare(zone: $__context_0) {
                  cents
                }
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_json_snapshot!(plan.into_executable(&read_supergraph_state("fixture/tests/context-remote-producer.supergraph.graphql")), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "a",
            "operationKind": "query",
            "operation": "{departure{__typename code ticket{__typename number}}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "departure"
              }
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "b",
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!){_entities(representations: $representations){...on Departure{zone}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Departure",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "code"
                    }
                  ]
                }
              ]
            }
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "departure"
              },
              {
                "Field": "ticket"
              }
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "a",
              "variableUsages": [
                "__context_0"
              ],
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!, $__context_0:String){_entities(representations: $representations){...on Ticket{fare(zone: $__context_0){cents}}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Ticket",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "number"
                    }
                  ]
                }
              ],
              "contextVariables": [
                "__context_0"
              ],
              "contextRewrites": [
                {
                  "path": [
                    "Parent",
                    {
                      "TypenameEquals": [
                        "Departure"
                      ]
                    },
                    {
                      "Key": "zone"
                    }
                  ],
                  "renameKeyTo": "__context_0"
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn context_selection_crosses_subgraphs_multiple_times() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-multi-hop.supergraph.graphql",
        parse_operation("{ departure { ticket { fare { cents } } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            departure {
              __typename
              platform {
                __typename
                code
              }
              ticket {
                __typename
                number
              }
            }
          }
        },
        Flatten(path: "departure.platform") {
          Fetch(service: "b") {
            {
              ... on Platform {
                __typename
                code
              }
            } =>
            {
              ... on Platform {
                station {
                  __typename
                  slug
                }
              }
            }
          },
        },
        Flatten(path: "departure.platform.station") {
          Fetch(service: "a") {
            {
              ... on Station {
                __typename
                slug
              }
            } =>
            {
              ... on Station {
                district {
                  zone
                }
              }
            }
          },
        },
        Flatten(path: "departure.ticket") {
          Fetch(service: "a") {
            {
              ... on Ticket {
                __typename
                number
              }
            } =>
            ($__context_0:String) {
              ... on Ticket {
                fare(zone: $__context_0) {
                  cents
                }
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_json_snapshot!(plan.into_executable(&read_supergraph_state("fixture/tests/context-multi-hop.supergraph.graphql")), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "a",
            "operationKind": "query",
            "operation": "{departure{__typename platform{__typename code} ticket{__typename number}}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "departure"
              },
              {
                "Field": "platform"
              }
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "b",
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!){_entities(representations: $representations){...on Platform{station{__typename slug}}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Platform",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "code"
                    }
                  ]
                }
              ]
            }
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "departure"
              },
              {
                "Field": "platform"
              },
              {
                "Field": "station"
              }
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "a",
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!){_entities(representations: $representations){...on Station{district{zone}}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Station",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "slug"
                    }
                  ]
                }
              ]
            }
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "departure"
              },
              {
                "Field": "ticket"
              }
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "a",
              "variableUsages": [
                "__context_0"
              ],
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!, $__context_0:String){_entities(representations: $representations){...on Ticket{fare(zone: $__context_0){cents}}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Ticket",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "number"
                    }
                  ]
                }
              ],
              "contextVariables": [
                "__context_0"
              ],
              "contextRewrites": [
                {
                  "path": [
                    "Parent",
                    {
                      "TypenameEquals": [
                        "Departure"
                      ]
                    },
                    {
                      "Key": "platform"
                    },
                    {
                      "Key": "station"
                    },
                    {
                      "Key": "district"
                    },
                    {
                      "Key": "zone"
                    }
                  ],
                  "renameKeyTo": "__context_0"
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn query_root_context_selects_a_sibling_field() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-query-root.supergraph.graphql",
        parse_operation("{ sunrise { localTime } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            __typename
            observatory {
              clock {
                timeZone
              }
            }
            sunrise {
              __typename
              date
            }
          }
        },
        Flatten(path: "sunrise") {
          Fetch(service: "a") {
            {
              ... on Sunrise {
                __typename
                date
              }
            } =>
            ($__context_0:String) {
              ... on Sunrise {
                localTime(tz: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_json_snapshot!(plan.into_executable(&read_supergraph_state("fixture/tests/context-query-root.supergraph.graphql")), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "a",
            "operationKind": "query",
            "operation": "{__typename observatory{clock{timeZone}} sunrise{__typename date}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "sunrise"
              }
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "a",
              "variableUsages": [
                "__context_0"
              ],
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!, $__context_0:String){_entities(representations: $representations){...on Sunrise{localTime(tz: $__context_0)}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Sunrise",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "date"
                    }
                  ]
                }
              ],
              "contextVariables": [
                "__context_0"
              ],
              "contextRewrites": [
                {
                  "path": [
                    "Parent",
                    {
                      "TypenameEquals": [
                        "Query"
                      ]
                    },
                    {
                      "Key": "observatory"
                    },
                    {
                      "Key": "clock"
                    },
                    {
                      "Key": "timeZone"
                    }
                  ],
                  "renameKeyTo": "__context_0"
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn context_is_resolved_before_a_key_transition() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-before-key-transition.supergraph.graphql",
        parse_operation("{ exhibit { print { edition creditLine } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "collection") {
          {
            exhibit {
              __typename
              catalog {
                rights {
                  licenseId
                }
              }
              print {
                __typename
                edition
              }
            }
          }
        },
        Flatten(path: "exhibit.print") {
          Fetch(service: "prints") {
            {
              ... on Print {
                __typename
                edition
              }
            } =>
            ($__context_0:ID) {
              ... on Print {
                creditLine(license: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_json_snapshot!(plan.into_executable(&read_supergraph_state("fixture/tests/context-before-key-transition.supergraph.graphql")), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "collection",
            "operationKind": "query",
            "operation": "{exhibit{__typename catalog{rights{licenseId}} print{__typename edition}}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "exhibit"
              },
              {
                "Field": "print"
              }
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "prints",
              "variableUsages": [
                "__context_0"
              ],
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!, $__context_0:ID){_entities(representations: $representations){...on Print{creditLine(license: $__context_0)}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Print",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "edition"
                    }
                  ]
                }
              ],
              "contextVariables": [
                "__context_0"
              ],
              "contextRewrites": [
                {
                  "path": [
                    "Parent",
                    {
                      "TypenameEquals": [
                        "Exhibit"
                      ]
                    },
                    {
                      "Key": "catalog"
                    },
                    {
                      "Key": "rights"
                    },
                    {
                      "Key": "licenseId"
                    }
                  ],
                  "renameKeyTo": "__context_0"
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn context_value_reuses_an_existing_fetch() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-existing-fetch.supergraph.graphql",
        parse_operation(
            r#"{ forecast(units: "metric") { station { code temperature { degrees } } } }"#,
        ),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "forecasts") {
          {
            forecast(units: "metric") {
              __typename
              scale
              station {
                __typename
                code
              }
            }
          }
        },
        Flatten(path: "forecast.station") {
          Fetch(service: "readings") {
            {
              ... on Station {
                __typename
                code
              }
            } =>
            ($__context_0:String) {
              ... on Station {
                temperature(unit: $__context_0) {
                  degrees
                }
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_json_snapshot!(plan.into_executable(&read_supergraph_state("fixture/tests/context-existing-fetch.supergraph.graphql")), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "forecasts",
            "operationKind": "query",
            "operation": "{forecast(units: \"metric\"){__typename scale station{__typename code}}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "forecast"
              },
              {
                "Field": "station"
              }
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "readings",
              "variableUsages": [
                "__context_0"
              ],
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!, $__context_0:String){_entities(representations: $representations){...on Station{temperature(unit: $__context_0){degrees}}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Station",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "code"
                    }
                  ]
                }
              ],
              "contextVariables": [
                "__context_0"
              ],
              "contextRewrites": [
                {
                  "path": [
                    "Parent",
                    {
                      "TypenameEquals": [
                        "Forecast"
                      ]
                    },
                    {
                      "Key": "scale"
                    }
                  ],
                  "renameKeyTo": "__context_0"
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn list_context_argument_preserves_its_type() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-list-argument.supergraph.graphql",
        parse_operation("{ rehearsal { mixer { openChannels } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            rehearsal {
              __typename
              patch {
                inputs
              }
              mixer {
                __typename
                serial
              }
            }
          }
        },
        Flatten(path: "rehearsal.mixer") {
          Fetch(service: "a") {
            {
              ... on Mixer {
                __typename
                serial
              }
            } =>
            ($__context_0:[String]) {
              ... on Mixer {
                openChannels(sources: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_json_snapshot!(plan.into_executable(&read_supergraph_state("fixture/tests/context-list-argument.supergraph.graphql")), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "a",
            "operationKind": "query",
            "operation": "{rehearsal{__typename patch{inputs} mixer{__typename serial}}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "rehearsal"
              },
              {
                "Field": "mixer"
              }
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "a",
              "variableUsages": [
                "__context_0"
              ],
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!, $__context_0:[String]){_entities(representations: $representations){...on Mixer{openChannels(sources: $__context_0)}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Mixer",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "serial"
                    }
                  ]
                }
              ],
              "contextVariables": [
                "__context_0"
              ],
              "contextRewrites": [
                {
                  "path": [
                    "Parent",
                    {
                      "TypenameEquals": [
                        "Rehearsal"
                      ]
                    },
                    {
                      "Key": "patch"
                    },
                    {
                      "Key": "inputs"
                    }
                  ],
                  "renameKeyTo": "__context_0"
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn multiple_context_arguments_merge_into_an_ancestor_fetch() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-merged-arguments.supergraph.graphql",
        parse_operation("{ expedition { itinerary { lodging { nights } } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "bookings") {
          {
            expedition {
              __typename
              ref
              destination {
                cityCode
              }
              partyId
            }
          }
        },
        Flatten(path: "expedition") {
          Fetch(service: "hotels") {
            {
              ... on Expedition {
                __typename
                ref
              }
            } =>
            ($__context_0:ID,$__context_1:ID) {
              ... on Expedition {
                __typename
                ref
                itinerary {
                  __typename
                  routeId
                  lodging(city: $__context_0, party: $__context_1) {
                    nights
                  }
                }
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_json_snapshot!(plan.into_executable(&read_supergraph_state("fixture/tests/context-merged-arguments.supergraph.graphql")), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "bookings",
            "operationKind": "query",
            "operation": "{expedition{__typename ref destination{cityCode} partyId}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "expedition"
              }
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "hotels",
              "variableUsages": [
                "__context_0",
                "__context_1"
              ],
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!, $__context_0:ID, $__context_1:ID){_entities(representations: $representations){...on Expedition{__typename ref itinerary{__typename routeId lodging(city: $__context_0, party: $__context_1){nights}}}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Expedition",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "ref"
                    }
                  ]
                }
              ],
              "contextVariables": [
                "__context_0",
                "__context_1"
              ],
              "contextRewrites": [
                {
                  "path": [
                    {
                      "TypenameEquals": [
                        "Expedition"
                      ]
                    },
                    {
                      "Key": "destination"
                    },
                    {
                      "Key": "cityCode"
                    }
                  ],
                  "renameKeyTo": "__context_0"
                },
                {
                  "path": [
                    {
                      "TypenameEquals": [
                        "Expedition"
                      ]
                    },
                    {
                      "Key": "partyId"
                    }
                  ],
                  "renameKeyTo": "__context_1"
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn unrelated_objects_share_a_context_name() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-shared-duck.supergraph.graphql",
        parse_operation("{ foo { u { field } } bar { u { field } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            foo {
              __typename
              prop
              u {
                ...a
              }
            }
            bar {
              __typename
              prop
              u {
                ...a
              }
            }
          }
          fragment a on U {
            __typename
            id
          }
        },
        BatchFetch(service: "a") {
          {
            _e0 {
              paths: [
                "bar.u"
              ]
              {
                ... on U {
                  __typename
                  id
                }
              }
            }
            _e1 {
              paths: [
                "foo.u"
              ]
              {
                ... on U {
                  __typename
                  id
                }
              }
            }
          }
          ($__context_1:String,$__context_0:String) {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on U {
                field(a: $__context_1)
              }
            }
            _e1: _entities(representations: $__batch_reps_1) {
              ... on U {
                field(a: $__context_0)
              }
            }
          }
        },
      },
    },
    "#);
    insta::assert_json_snapshot!(plan.into_executable(&read_supergraph_state("fixture/tests/context-shared-duck.supergraph.graphql")), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "a",
            "operationKind": "query",
            "operation": "{foo{__typename prop u{...a}} bar{__typename prop u{...a}}}\n\nfragment a on U {__typename id}\n"
          },
          {
            "kind": "BatchFetch",
            "serviceName": "a",
            "variableUsages": [
              "__context_0",
              "__context_1"
            ],
            "operationKind": "query",
            "operation": "query($__batch_reps_0:[_Any!]!, $__batch_reps_1:[_Any!]!, $__context_1:String, $__context_0:String){_e0: _entities(representations: $__batch_reps_0){...on U{field(a: $__context_1)}} _e1: _entities(representations: $__batch_reps_1){...on U{field(a: $__context_0)}}}",
            "entityBatch": {
              "aliases": [
                {
                  "alias": "_e0",
                  "representationsVariableName": "__batch_reps_0",
                  "paths": [
                    [
                      {
                        "Field": "bar"
                      },
                      {
                        "Field": "u"
                      }
                    ]
                  ],
                  "requires": [
                    {
                      "kind": "InlineFragment",
                      "typeCondition": "U",
                      "selections": [
                        {
                          "kind": "Field",
                          "name": "__typename"
                        },
                        {
                          "kind": "Field",
                          "name": "id"
                        }
                      ]
                    }
                  ],
                  "contextVariables": [
                    "__context_1"
                  ],
                  "contextRewrites": [
                    {
                      "path": [
                        "Parent",
                        {
                          "TypenameEquals": [
                            "Bar"
                          ]
                        },
                        {
                          "Key": "prop"
                        }
                      ],
                      "renameKeyTo": "__context_1"
                    }
                  ]
                },
                {
                  "alias": "_e1",
                  "representationsVariableName": "__batch_reps_1",
                  "paths": [
                    [
                      {
                        "Field": "foo"
                      },
                      {
                        "Field": "u"
                      }
                    ]
                  ],
                  "requires": [
                    {
                      "kind": "InlineFragment",
                      "typeCondition": "U",
                      "selections": [
                        {
                          "kind": "Field",
                          "name": "__typename"
                        },
                        {
                          "kind": "Field",
                          "name": "id"
                        }
                      ]
                    }
                  ],
                  "contextVariables": [
                    "__context_0"
                  ],
                  "contextRewrites": [
                    {
                      "path": [
                        "Parent",
                        {
                          "TypenameEquals": [
                            "Foo"
                          ]
                        },
                        {
                          "Key": "prop"
                        }
                      ],
                      "renameKeyTo": "__context_0"
                    }
                  ]
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn shared_context_name_selects_fields_by_type() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-shared-conditions.supergraph.graphql",
        parse_operation("{ foo { u { field } } bar { u { field } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            foo {
              __typename
              prop
              u {
                ...a
              }
            }
            bar {
              __typename
              prop2
              u {
                ...a
              }
            }
          }
          fragment a on U {
            __typename
            id
          }
        },
        BatchFetch(service: "a") {
          {
            _e0 {
              paths: [
                "bar.u"
              ]
              {
                ... on U {
                  __typename
                  id
                }
              }
            }
            _e1 {
              paths: [
                "foo.u"
              ]
              {
                ... on U {
                  __typename
                  id
                }
              }
            }
          }
          ($__context_1:String,$__context_0:String) {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on U {
                field(a: $__context_1)
              }
            }
            _e1: _entities(representations: $__batch_reps_1) {
              ... on U {
                field(a: $__context_0)
              }
            }
          }
        },
      },
    },
    "#);
    insta::assert_json_snapshot!(plan.into_executable(&read_supergraph_state("fixture/tests/context-shared-conditions.supergraph.graphql")), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "a",
            "operationKind": "query",
            "operation": "{foo{__typename prop u{...a}} bar{__typename prop2 u{...a}}}\n\nfragment a on U {__typename id}\n"
          },
          {
            "kind": "BatchFetch",
            "serviceName": "a",
            "variableUsages": [
              "__context_0",
              "__context_1"
            ],
            "operationKind": "query",
            "operation": "query($__batch_reps_0:[_Any!]!, $__batch_reps_1:[_Any!]!, $__context_1:String, $__context_0:String){_e0: _entities(representations: $__batch_reps_0){...on U{field(a: $__context_1)}} _e1: _entities(representations: $__batch_reps_1){...on U{field(a: $__context_0)}}}",
            "entityBatch": {
              "aliases": [
                {
                  "alias": "_e0",
                  "representationsVariableName": "__batch_reps_0",
                  "paths": [
                    [
                      {
                        "Field": "bar"
                      },
                      {
                        "Field": "u"
                      }
                    ]
                  ],
                  "requires": [
                    {
                      "kind": "InlineFragment",
                      "typeCondition": "U",
                      "selections": [
                        {
                          "kind": "Field",
                          "name": "__typename"
                        },
                        {
                          "kind": "Field",
                          "name": "id"
                        }
                      ]
                    }
                  ],
                  "contextVariables": [
                    "__context_1"
                  ],
                  "contextRewrites": [
                    {
                      "path": [
                        "Parent",
                        {
                          "TypenameEquals": [
                            "Bar"
                          ]
                        },
                        {
                          "Key": "prop2"
                        }
                      ],
                      "renameKeyTo": "__context_1"
                    }
                  ]
                },
                {
                  "alias": "_e1",
                  "representationsVariableName": "__batch_reps_1",
                  "paths": [
                    [
                      {
                        "Field": "foo"
                      },
                      {
                        "Field": "u"
                      }
                    ]
                  ],
                  "requires": [
                    {
                      "kind": "InlineFragment",
                      "typeCondition": "U",
                      "selections": [
                        {
                          "kind": "Field",
                          "name": "__typename"
                        },
                        {
                          "kind": "Field",
                          "name": "id"
                        }
                      ]
                    }
                  ],
                  "contextVariables": [
                    "__context_0"
                  ],
                  "contextRewrites": [
                    {
                      "path": [
                        "Parent",
                        {
                          "TypenameEquals": [
                            "Foo"
                          ]
                        },
                        {
                          "Key": "prop"
                        }
                      ],
                      "renameKeyTo": "__context_0"
                    }
                  ]
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn union_context_with_type_conditions() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(
            r#"{ viewer { ... on User { txs { fromUnion } } ... on Other { txs { fromUnion } } } }"#,
        ),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            viewer {
              __typename
              ... on User {
                __typename
                currency
                txs {
                  ...a
                }
              }
              ... on Other {
                __typename
                currency
                txs {
                  ...a
                }
              }
            }
          }
          fragment a on Transaction {
            __typename
            id
          }
        },
        BatchFetch(service: "a") {
          {
            _e0 {
              paths: [
                "viewer|[Other].txs.@"
              ]
              {
                ... on Transaction {
                  __typename
                  id
                }
              }
            }
            _e1 {
              paths: [
                "viewer|[User].txs.@"
              ]
              {
                ... on Transaction {
                  __typename
                  id
                }
              }
            }
          }
          ($__context_1:String,$__context_0:String) {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on Transaction {
                fromUnion(code: $__context_1)
              }
            }
            _e1: _entities(representations: $__batch_reps_1) {
              ... on Transaction {
                fromUnion(code: $__context_0)
              }
            }
          }
        },
      },
    },
    "#);
    insta::assert_json_snapshot!(query_plan, @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "a",
            "operationKind": "query",
            "operation": "{viewer{__typename ...on User{__typename currency txs{...a}} ...on Other{__typename currency txs{...a}}}}\n\nfragment a on Transaction {__typename id}\n"
          },
          {
            "kind": "BatchFetch",
            "serviceName": "a",
            "variableUsages": [
              "__context_0",
              "__context_1"
            ],
            "operationKind": "query",
            "operation": "query($__batch_reps_0:[_Any!]!, $__batch_reps_1:[_Any!]!, $__context_1:String, $__context_0:String){_e0: _entities(representations: $__batch_reps_0){...on Transaction{fromUnion(code: $__context_1)}} _e1: _entities(representations: $__batch_reps_1){...on Transaction{fromUnion(code: $__context_0)}}}",
            "entityBatch": {
              "aliases": [
                {
                  "alias": "_e0",
                  "representationsVariableName": "__batch_reps_0",
                  "paths": [
                    [
                      {
                        "Field": "viewer"
                      },
                      {
                        "TypeCondition": [
                          "Other"
                        ]
                      },
                      {
                        "Field": "txs"
                      },
                      "@"
                    ]
                  ],
                  "requires": [
                    {
                      "kind": "InlineFragment",
                      "typeCondition": "Transaction",
                      "selections": [
                        {
                          "kind": "Field",
                          "name": "__typename"
                        },
                        {
                          "kind": "Field",
                          "name": "id"
                        }
                      ]
                    }
                  ],
                  "contextVariables": [
                    "__context_1"
                  ],
                  "contextRewrites": [
                    {
                      "path": [
                        "Parent",
                        {
                          "TypenameEquals": [
                            "User"
                          ]
                        },
                        {
                          "Key": "currency"
                        }
                      ],
                      "renameKeyTo": "__context_1"
                    },
                    {
                      "path": [
                        "Parent",
                        {
                          "TypenameEquals": [
                            "Other"
                          ]
                        },
                        {
                          "Key": "currency"
                        }
                      ],
                      "renameKeyTo": "__context_1"
                    }
                  ]
                },
                {
                  "alias": "_e1",
                  "representationsVariableName": "__batch_reps_1",
                  "paths": [
                    [
                      {
                        "Field": "viewer"
                      },
                      {
                        "TypeCondition": [
                          "User"
                        ]
                      },
                      {
                        "Field": "txs"
                      },
                      "@"
                    ]
                  ],
                  "requires": [
                    {
                      "kind": "InlineFragment",
                      "typeCondition": "Transaction",
                      "selections": [
                        {
                          "kind": "Field",
                          "name": "__typename"
                        },
                        {
                          "kind": "Field",
                          "name": "id"
                        }
                      ]
                    }
                  ],
                  "contextVariables": [
                    "__context_0"
                  ],
                  "contextRewrites": [
                    {
                      "path": [
                        "Parent",
                        {
                          "TypenameEquals": [
                            "User"
                          ]
                        },
                        {
                          "Key": "currency"
                        }
                      ],
                      "renameKeyTo": "__context_0"
                    },
                    {
                      "path": [
                        "Parent",
                        {
                          "TypenameEquals": [
                            "Other"
                          ]
                        },
                        {
                          "Key": "currency"
                        }
                      ],
                      "renameKeyTo": "__context_0"
                    }
                  ]
                }
              ]
            }
          }
        ]
      }
    }
    "#);

    Ok(())
}

#[test]
fn multiple_arguments_from_different_ancestors() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-outer.supergraph.graphql",
        parse_operation(r#"{ outer { user { txs { multiple } } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            outer {
              __typename
              code
              user {
                __typename
                currency
                txs {
                  __typename
                  id
                }
              }
            }
          }
        },
        Flatten(path: "outer.user.txs.@") {
          Fetch(service: "a") {
            {
              ... on Transaction {
                __typename
                id
              }
            } =>
            ($__context_0:String,$__context_1:String) {
              ... on Transaction {
                multiple(code: $__context_0, outer: $__context_1)
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

#[test]
fn requires_and_context_on_one_field() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ users { txs { required } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            users {
              __typename
              currency
              txs {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "users.@.txs.@") {
          Fetch(service: "b") {
            {
              ... on Transaction {
                __typename
                id
              }
            } =>
            {
              ... on Transaction {
                base
              }
            }
          },
        },
        Flatten(path: "users.@.txs.@") {
          Fetch(service: "a") {
            {
              ... on Transaction {
                __typename
                base
                id
              }
            } =>
            ($__context_0:String) {
              ... on Transaction {
                required(code: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

#[test]
fn context_field_under_include() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(
            r#"query($include: Boolean!) { users { txs { amount @include(if: $include) } } }"#,
        ),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            users {
              __typename
              currency
              txs {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "users.@.txs.@") {
          Fetch(service: "a", if: $include) {
            {
              ... on Transaction {
                __typename
                id
              }
            } =>
            ($__context_0:String) {
              ... on Transaction {
                amount(code: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

#[test]
fn client_alias_colliding_with_context_key() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ users { currency: id txs { amount } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            users {
              __typename
              currency: id
              _internal_qp_alias_0: currency
              txs {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "users.@.txs.@") {
          Fetch(service: "a") {
            {
              ... on Transaction {
                __typename
                id
              }
            } =>
            ($__context_0:String) {
              ... on Transaction {
                amount(code: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

#[test]
fn two_root_fields_batch_into_one_fetch() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ users { txs { amount } } secondUsers { txs { amount } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            users {
              ...a
            }
            secondUsers {
              ...a
            }
          }
          fragment a on User {
            __typename
            currency
            txs {
              __typename
              id
            }
          }
        },
        BatchFetch(service: "a") {
          {
            _e0 {
              paths: [
                "secondUsers.@.txs.@"
              ]
              {
                ... on Transaction {
                  __typename
                  id
                }
              }
            }
            _e1 {
              paths: [
                "users.@.txs.@"
              ]
              {
                ... on Transaction {
                  __typename
                  id
                }
              }
            }
          }
          ($__context_1:String,$__context_0:String) {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on Transaction {
                amount(code: $__context_1)
              }
            }
            _e1: _entities(representations: $__batch_reps_1) {
              ... on Transaction {
                amount(code: $__context_0)
              }
            }
          }
        },
      },
    },
    "#);

    Ok(())
}

#[test]
fn multi_type_fetch_does_not_require_contexts_from_mutually_exclusive_ancestors(
) -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-non-null.supergraph.graphql",
        parse_operation(
            "{ viewer { ... on User { txs { amount } } ... on Other { txs { amount } } } }",
        ),
    )?;
    let plan = plan.to_string();
    assert!(!plan.contains("BatchFetch"));
    assert!(
        plan.contains("Flatten(path: \"viewer|[User].txs.@\")"),
        "{plan}"
    );
    assert!(
        plan.contains("Flatten(path: \"viewer|[Other].txs.@\")"),
        "{plan}"
    );
    Ok(())
}

#[test]
fn context_field_under_skip() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"query($skip: Boolean!) { users { txs { amount @skip(if: $skip) } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            users {
              __typename
              currency
              txs {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "users.@.txs.@") {
          Fetch(service: "a", if: !$skip) {
            {
              ... on Transaction {
                __typename
                id
              }
            } =>
            ($__context_0:String) {
              ... on Transaction {
                amount(code: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

#[test]
fn client_alias_on_ancestor_field() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ renamed: users { txs { amount } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            renamed: users {
              __typename
              currency
              txs {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "renamed.@.txs.@") {
          Fetch(service: "a") {
            {
              ... on Transaction {
                __typename
                id
              }
            } =>
            ($__context_0:String) {
              ... on Transaction {
                amount(code: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

#[test]
fn cross_subgraph_merges_into_two_fetches() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-cross.supergraph.graphql",
        parse_operation(r#"{ user { lastTransaction { amountInUserCurrency } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            user {
              __typename
              id
              userCurrency {
                isoCode
              }
            }
          }
        },
        Flatten(path: "user") {
          Fetch(service: "b") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            ($__context_0:String) {
              ... on User {
                __typename
                id
                lastTransaction {
                  __typename
                  id
                  amountInUserCurrency(currencyCode: $__context_0)
                }
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_json_snapshot!(query_plan, @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "a",
            "operationKind": "query",
            "operation": "{user{__typename id userCurrency{isoCode}}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "user"
              }
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "b",
              "variableUsages": [
                "__context_0"
              ],
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!, $__context_0:String){_entities(representations: $representations){...on User{__typename id lastTransaction{__typename id amountInUserCurrency(currencyCode: $__context_0)}}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "User",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "id"
                    }
                  ]
                }
              ],
              "contextVariables": [
                "__context_0"
              ],
              "contextRewrites": [
                {
                  "path": [
                    {
                      "TypenameEquals": [
                        "User"
                      ]
                    },
                    {
                      "Key": "userCurrency"
                    },
                    {
                      "Key": "isoCode"
                    }
                  ],
                  "renameKeyTo": "__context_0"
                }
              ]
            }
          }
        ]
      }
    }
    "#);

    Ok(())
}

#[test]
fn context_in_requires_selection_is_unsupported() {
    // inline, not a fixture, so `generated` doesn't plan random operations against it
    let supergraph = r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "")
            B @join__graph(name: "b", url: "")
        }
        type Query @join__type(graph: A) @join__type(graph: B) {
            outer: Outer @join__field(graph: A)
        }
        type Outer @join__type(graph: A) @context(name: "a__outer") {
            code: String
            user: User
        }
        type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            txs: [Transaction] @join__field(graph: A) @join__field(graph: B, external: true)
            total: Int @join__field(graph: B, requires: "txs { amount }")
        }
        type Transaction @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            amount: Int @join__field(graph: A, contextArguments: [
                {context: "a__outer", name: "code", type: "String", selection: "{ code }"}
            ]) @join__field(graph: B, external: true)
        }
    "#;
    let error = build_query_plan_from_sdl(
        supergraph,
        parse_operation("{ outer { user { total } } }"),
        Default::default(),
        Default::default(),
    )
    .unwrap_err();

    insta::assert_snapshot!(error, @"failed to build fetch graph: @fromContext on a field selected by @requires or another @fromContext selection is not supported");
}

#[test]
fn context_is_unsatisfiable_without_an_ancestor_or_a_resolvable_selection() {
    for query in [
        // no ancestor with the context
        "{ transaction { amount } }",
        // nearest ancestor can't resolve the selection
        "{ broken { txs { amount } } }",
        // no fallback to a farther ancestor
        "{ users { broken { txs { amount } } } }",
    ] {
        let error = build_query_plan_with_defaults(
            "fixture/tests/context-edge-cases.supergraph.graphql",
            parse_operation(query),
        )
        .unwrap_err();

        insta::allow_duplicates! {
            insta::assert_snapshot!(error, @"walker failed to locate path: No paths found for selection item: amount");
        }
    }
}

#[test]
fn context_requires_a_locally_resolvable_entity_key() {
    let supergraph = read_supergraph("fixture/tests/context-edge-cases.supergraph.graphql");
    let transaction =
        r#"type Transaction @join__type(graph: A, key: "id") @join__type(graph: B, key: "id")"#;
    for supergraph in [
        // no key
        supergraph.replace(
            transaction,
            "type Transaction @join__type(graph: A) @join__type(graph: B)",
        ),
        // non-resolvable key
        supergraph.replace(
            transaction,
            r#"type Transaction @join__type(graph: A, key: "id", resolvable: false) @join__type(graph: B, key: "id", resolvable: false)"#,
        ),
        // key field is external
        supergraph.replace(
            "id: ID!\n    base:",
            "id: ID! @join__field(graph: A, external: true) @join__field(graph: B, external: true)\n    base:",
        ),
    ] {
        let error = build_query_plan_from_sdl(
            &supergraph,
            parse_operation("{ users { txs { amount } } }"),
            Default::default(),
            Default::default(),
        )
        .unwrap_err();

        insta::allow_duplicates! {
            insta::assert_snapshot!(error, @"walker failed to locate path: No paths found for selection item: amount");
        }
    }
}

#[test]
fn context_from_the_implementation_of_an_interface_ancestor() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-interface-implementation.supergraph.graphql",
        parse_operation("{ accounts { wallet { discount } } }"),
    )?;

    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            accounts {
              __typename
              ... on Member {
                plan
              }
              ... on Guest {
                plan
              }
              wallet {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "accounts.@.wallet") {
          Fetch(service: "a") {
            {
              ... on Wallet {
                __typename
                id
              }
            } =>
            ($__context_0:String) {
              ... on Wallet {
                discount(plan: $__context_0)
              }
            }
          },
        },
      },
    },
    "#);
    let plan = serde_json::to_value(plan)?;
    assert_eq!(
        plan["node"]["nodes"][1]["node"]["contextRewrites"],
        serde_json::json!([
            {
                "path": ["Parent", {"TypenameEquals": ["Member"]}, {"Key": "plan"}],
                "renameKeyTo": "__context_0"
            },
            {
                "path": ["Parent", {"TypenameEquals": ["Guest"]}, {"Key": "plan"}],
                "renameKeyTo": "__context_0"
            }
        ])
    );
    Ok(())
}

// The tests below plan against supergraphs composed from real subgraphs, one for each shape
// that composition (federation-composition#335) accepts.

fn plan_composed(fixture: &str, query: &str) -> Result<String, Box<dyn Error>> {
    Ok(build_query_plan_with_defaults(
        &format!("fixture/tests/{fixture}.supergraph.graphql"),
        parse_operation(query),
    )?
    .to_string())
}

#[test]
fn requires_selection_that_sets_its_own_context() -> Result<(), Box<dyn Error>> {
    // `b` requires `offer { value }`, and `value` reads the context of `plan`, which is the
    // parent of the requiring field
    let plan = plan_composed("context-with-directives", "{ plan { discount } }")?;
    insta::assert_snapshot!(plan, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            plan {
              __typename
              id
              tier
              offer {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "plan.offer") {
          Fetch(service: "a") {
            {
              ... on Offer {
                __typename
                id
              }
            } =>
            ($__context_0:String) {
              ... on Offer {
                value(tier: $__context_0)
              }
            }
          },
        },
        Flatten(path: "plan") {
          Fetch(service: "b") {
            {
              ... on Plan {
                __typename
                offer {
                  value
                }
                id
              }
            } =>
            {
              ... on Plan {
                discount
              }
            }
          },
        },
      },
    },
    "#);
    // the client selects the same contextual field the requirement selects
    let plan = plan_composed(
        "context-with-directives",
        "{ plan { discount offer { value } } }",
    )?;
    insta::assert_snapshot!(plan, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            plan {
              __typename
              id
              tier
              offer {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "plan.offer") {
          Fetch(service: "a") {
            {
              ... on Offer {
                __typename
                id
              }
            } =>
            ($__context_0:String) {
              ... on Offer {
                value(tier: $__context_0)
              }
            }
          },
        },
        Flatten(path: "plan") {
          Fetch(service: "b") {
            {
              ... on Plan {
                __typename
                offer {
                  value
                }
                id
              }
            } =>
            {
              ... on Plan {
                discount
              }
            }
          },
        },
      },
    },
    "#);
    Ok(())
}

/// `wallet` sits on the `Account` interface, so its `discount` is planned per account type, each
/// with a context variable that reads that type's `plan`. The `Member` call asks for `discount`,
/// the `Guest` one for `a3_discount: discount`. Merged, every wallet would get both, and a
/// `Member` wallet's `a3_discount` would read a `Guest` plan, `null` for it.
#[test]
fn per_type_contextual_fields_under_other_aliases_stay_apart() -> Result<(), Box<dyn Error>> {
    let document = parse_operation(
        r#"
        query ($v15: Boolean! = false, $v4: Boolean!, $v6: Boolean! = false) {
          accounts {
            ... @skip(if: $v15) {
              wallet {
                discount
                ... {
                  a3_discount: discount @skip(if: $v6)
                  discount @skip(if: $v4)
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-interface-implementation.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{query_plan}"), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          query ($v15:Boolean!=false) {
            accounts {
              __typename
              ... on Guest {
                __typename
                plan @skip(if: $v15)
                wallet @skip(if: $v15) {
                  ...a
                }
              }
              ... on Member {
                __typename
                plan @skip(if: $v15)
                wallet @skip(if: $v15) {
                  ...a
                }
              }
            }
          }
          fragment a on Wallet {
            __typename
            id
          }
        },
        BatchFetch(service: "a") {
          {
            _e0(if: !$v15) {
              paths: [
                "accounts.@|[Member].wallet"
              ]
              {
                ... on Wallet {
                  __typename
                  id
                }
              }
            }
            _e1(if: !$v15) {
              paths: [
                "accounts.@|[Guest].wallet"
              ]
              {
                ... on Wallet {
                  __typename
                  id
                }
              }
            }
          }
          ($v15:Boolean!=false,$v4:Boolean!,$v6:Boolean!=false,$__context_1:String,$__context_0:String) {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on Wallet {
                ... on Wallet @skip(if: $v4) {
                  ...a
                }
                ... on Wallet @skip(if: $v6) {
                  a3_discount: discount(plan: $__context_1)
                }
                ... on Wallet @skip(if: $v15) {
                  ...a
                }
              }
            }
            _e1: _entities(representations: $__batch_reps_1) {
              ... on Wallet {
                ... on Wallet @skip(if: $v4) {
                  ...b
                }
                ... on Wallet @skip(if: $v6) {
                  a3_discount: discount(plan: $__context_0)
                }
                ... on Wallet @skip(if: $v15) {
                  ...b
                }
              }
            }
          }
          fragment a on Wallet {
            ... on Wallet {
              discount(plan: $__context_1)
            }
          }
          fragment b on Wallet {
            ... on Wallet {
              discount(plan: $__context_0)
            }
          }
        },
      },
    },
    "#);

    Ok(())
}

/// `amountInUserCurrency` under `@include` and again under `@skip` reads the same `userCurrency`.
/// Merged into one call, both copies take the same context variable, with one each they'd be one
/// response key with other arguments, which the subgraph rejects.
#[test]
fn same_context_value_under_a_condition_shares_its_variable() -> Result<(), Box<dyn Error>> {
    let document = parse_operation(
        r#"
        query ($a: Boolean!, $b: Boolean!) {
          user {
            lastTransaction {
              ... @include(if: $a) {
                amountInUserCurrency
              }
              ... @skip(if: $b) {
                amountInUserCurrency
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/context-cross.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{query_plan}"), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            user {
              __typename
              id
              userCurrency {
                isoCode
              }
            }
          }
        },
        Flatten(path: "user") {
          Fetch(service: "b") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            ($a:Boolean!,$b:Boolean!,$__context_0:String) {
              ... on User {
                __typename
                id
                lastTransaction {
                  ... on Transaction @include(if: $a) {
                    __typename
                    id
                    ... on Transaction @include(if: $a) {
                      ...a
                    }
                  }
                  ... on Transaction @skip(if: $b) {
                    __typename
                    id
                    ... on Transaction @skip(if: $b) {
                      ...a
                    }
                  }
                }
              }
            }
            fragment a on Transaction {
              amountInUserCurrency(currencyCode: $__context_0)
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

/// Both fields read context from `expedition` under `itinerary @include(if: $show)`. Their
/// context selections land inside `... on Expedition @include(if: $show)` in the root fetch.
/// `transferMinutes` needs another fetch for `destination { hub }`. Its path omits the
/// fragment, so merging it has to find `expedition.destination` inside the fragment.
#[test]
fn context_fields_under_a_conditional_field_merge_into_their_fragment() -> Result<(), Box<dyn Error>>
{
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-merged-arguments.supergraph.graphql",
        parse_operation(
            "query ($show: Boolean!) { expedition { itinerary @include(if: $show) { lodging { nights } transferMinutes } } }",
        ),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "bookings") {
          query ($show:Boolean!) {
            expedition {
              __typename
              ref
              ... on Expedition @include(if: $show) {
                __typename
                destination {
                  __typename
                  cityCode
                  placeId
                  latitude
                  longitude
                }
                partyId
                ref
              }
            }
          }
        },
        Parallel {
          Flatten(path: "expedition.destination") {
            Fetch(service: "airports", if: $show) {
              {
                ... on Destination {
                  __typename
                  latitude
                  longitude
                  placeId
                }
              } =>
              {
                ... on Destination {
                  hub
                }
              }
            },
          },
          Flatten(path: "expedition") {
            Fetch(service: "hotels", if: $show) {
              {
                ... on Expedition {
                  __typename
                  ref
                }
              } =>
              ($__context_0:ID,$__context_1:ID) {
                ... on Expedition {
                  __typename
                  ref
                  itinerary {
                    __typename
                    routeId
                    lodging(city: $__context_0, party: $__context_1) {
                      nights
                    }
                  }
                }
              }
            },
          },
        },
        Flatten(path: "expedition.itinerary") {
          Fetch(service: "shuttles", if: $show) {
            {
              ... on Itinerary {
                __typename
                routeId
              }
            } =>
            ($__context_2:ID) {
              ... on Itinerary {
                transferMinutes(airport: $__context_2)
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}
