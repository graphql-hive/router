use crate::query_planner::{
    connectors::{
        mapping::{
            test_values::{variables, ApplyToTestValue},
            Selection, StringTemplate,
        },
        ConnectVersion, ConnectorHttpMethod, HeaderValue,
    },
    graph::PlannerOverrideContext,
    planner::{plan_nodes::planning::QueryPlan, Planner},
    tests::testkit::{
        build_defer_display_plan, build_query_plan, build_query_plan_from_sdl,
        build_query_plan_with_defaults, init_logger, read_supergraph,
    },
    utils::parsing::{parse_operation, parse_schema},
};

use http::HeaderName;
use serde_json::json;
use std::{error::Error, sync::Arc};

mod expansion;

macro_rules! fixtures {
    ($name:literal) => {
        [
            concat!(
                "src/query_planner/tests/fixtures/connectors/",
                $name,
                "/supergraph.graphql"
            ),
            concat!(
                "src/query_planner/tests/fixtures/connectors/",
                $name,
                "/supergraph.hive.graphql"
            ),
        ]
    };
}

const CATALOG: [&str; 2] = fixtures!("catalog");
const LIBRARY: [&str; 2] = fixtures!("library");
const REPORTS: &str = "src/query_planner/tests/fixtures/connectors/reports/supergraph.graphql";
const INVENTORY: &str = "src/query_planner/tests/fixtures/connectors/inventory/supergraph.graphql";
const NODES: [&str; 2] = fixtures!("nodes");
const BATCH: [&str; 2] = fixtures!("batch");
const NAMESPACES: [&str; 2] = fixtures!("namespaces");
const NESTED_KEY: [&str; 2] = fixtures!("nested-key");

fn matching_plan(
    [rover, hive]: [&str; 2],
    document: graphql_tools::parser::query::Document<'static, String>,
) -> Result<QueryPlan, Box<dyn Error>> {
    let expected = build_query_plan_with_defaults(rover, document.clone())?;
    let actual = build_query_plan_with_defaults(hive, document)?;
    assert_eq!(expected.to_string(), actual.to_string(), "{hive}");
    Ok(expected)
}

#[test]
fn plans_interface_entities_and_interface_only_results() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ recent { title } nodes { id ... on Film { director } } }");
    let query_plan = matching_plan(NODES, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Parallel {
          Fetch(service: "nodes_Query_nodes_0") {
            {
              nodes {
                __typename
                id
                ... on Film {
                  __typename
                  id
                }
              }
            }
          },
          Fetch(service: "reading") {
            {
              recent {
                __typename
                id
              }
            }
          },
        },
        BatchFetch(service: "nodes_Query_node_0") {
          {
            _e0 {
              paths: [
                "nodes.@|[Film]"
              ]
              {
                ... on Film {
                  __typename
                  id
                }
              }
            }
            _e1 {
              paths: [
                "recent.@"
              ]
              {
                ... on Book {
                  __typename
                  id
                }
              }
            }
          }
          {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on Film {
                director
              }
            }
            _e1: _entities(representations: $__batch_reps_1) {
              ... on Book {
                title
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
fn plans_connector_requirements_with_override_active() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ stock(filter: {color: RED}) { color leadTime } }");
    let query_plan = build_query_plan(
        INVENTORY,
        document,
        PlannerOverrideContext::from_percentage(0.0),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "rest_Query_stock_0") {
          {
            stock(filter: {color: RED}) {
              __typename
              color
              id
            }
          }
        },
        Flatten(path: "stock.@") {
          Fetch(service: "inventory") {
            {
              ... on Stock {
                __typename
                id
              }
            } =>
            {
              ... on Stock {
                warehouse {
                  postcode
                }
              }
            }
          },
        },
        Flatten(path: "stock.@") {
          Fetch(service: "rest_Stock_leadTime_0") {
            {
              ... on Stock {
                __typename
                id
                warehouse {
                  postcode
                }
              }
            } =>
            {
              ... on Stock {
                leadTime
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
fn plans_connector_requirements_with_override_inactive() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ stock(filter: {color: RED}) { color leadTime } }");
    let query_plan = build_query_plan(
        INVENTORY,
        document,
        PlannerOverrideContext::from_percentage(90.0),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "rest_Query_stock_0") {
          {
            stock(filter: {color: RED}) {
              __typename
              color
              id
            }
          }
        },
        Flatten(path: "stock.@") {
          Fetch(service: "inventory") {
            {
              ... on Stock {
                __typename
                id
              }
            } =>
            {
              ... on Stock {
                leadTime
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
fn plans_connector_returning_its_parent_type() -> Result<(), Box<dyn Error>> {
    init_logger();
    let sdl = read_supergraph(INVENTORY)
        .replace("available: Boolean", "related: Stock")
        .replace(
            r#"selection: "$(true)""#,
            r#"http: {GET: "https://stock.example.com/{$this.id}/related"}, selection: "id color""#,
        );
    let plan = build_query_plan_from_sdl(
        &sdl,
        parse_operation("{ stock { related { id color } } }"),
        Default::default(),
        Default::default(),
    )?
    .to_string();
    assert!(plan.contains(r#"Fetch(service: "rest_Query_stock_0")"#));
    assert!(plan.contains(r#"Fetch(service: "rest_Stock_related_0")"#));
    assert_eq!(plan.matches("Fetch(").count(), 2);
    Ok(())
}

#[test]
fn plans_connector_path_local_fields() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ compareStock { early { color } late { id } } }");
    let query_plan = build_query_plan_with_defaults(INVENTORY, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Fetch(service: "rest_Query_compareStock_0") {
        {
          compareStock {
            early {
              color
            }
            late {
              id
            }
          }
        }
      },
    },
    "#);

    assert!(build_query_plan_with_defaults(
        INVENTORY,
        parse_operation("{ compareStock { late { color } } }"),
    )
    .is_err());
    assert!(
        build_query_plan_with_defaults(INVENTORY, parse_operation("{ stock { visible } }"))
            .is_err()
    );
    Ok(())
}

#[test]
fn plans_connector_field_with_partially_overlapping_key() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ issue { reporter { id displayName } } }");
    let query_plan = matching_plan(NESTED_KEY, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "issues_Query_issue_0") {
          {
            issue {
              __typename
              reporter {
                id
              }
            }
          }
        },
        Flatten(path: "issue") {
          Fetch(service: "issues_Issue_reporter_0") {
            {
              ... on Issue {
                __typename
                reporter {
                  id
                }
              }
            } =>
            {
              ... on Issue {
                reporter {
                  displayName
                  id
                }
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
fn plans_connector_defer() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          plants {
            name
            ... @defer(label: "observations") {
              observations { key: reference notes }
            }
          }
        }
        "#,
    );
    let [rover, hive] = CATALOG;
    let query_plan = build_defer_display_plan(rover, document.clone())?;
    assert_eq!(
        query_plan.to_string(),
        build_defer_display_plan(hive, document)?.to_string()
    );

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Defer {
        Primary {
          { plants { name } }:
          Fetch(service: "catalog_Query_plants_0", id: 2) {
            {plants{__typename name id}}
          },
        }, [
          Deferred(depends: [2], path: "plants.@", label: "observations") {
            { observations { key: reference notes } }:
            Sequence {
              Flatten(path: "plants.@") {
                Fetch(service: "catalog_Plant_observations_0", id: 3) {
                  {
                    ... on Plant {
                      __typename
                      id
                    }
                  } =>
                  query($representations:[_Any!]!){_entities(representations: $representations){...on Plant{observations{__typename id}}}}
                },
              },
              Flatten(path: "plants.@.observations.@") {
                Fetch(service: "catalog_Observation_0", id: 4) {
                  {
                    ... on Observation {
                      __typename
                      id
                    }
                  } =>
                  query($representations:[_Any!]!){_entities(representations: $representations){...on Observation{key: reference notes}}}
                },
              },
            },
          },
        ]
      },
    },
    "#);
    Ok(())
}

#[test]
fn plans_connector_virtual_entity_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ stock { available } }");
    let query_plan = build_query_plan_with_defaults(INVENTORY, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "rest_Query_stock_0") {
          {
            stock {
              __typename
            }
          }
        },
        Flatten(path: "stock.@") {
          Fetch(service: "rest_Stock_available_0") {
            {
              ... on Stock {
                __typename
              }
            } =>
            {
              ... on Stock {
                available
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
fn plans_connector_graphql_provides_and_requires() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(r#"{ stockById(id: "one") { color visible } stock { color } }"#);
    let query_plan = build_query_plan_with_defaults(INVENTORY, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Parallel {
        Fetch(service: "rest_Query_stock_0") {
          {
            stock {
              color
            }
          }
        },
        Fetch(service: "inventory") {
          {
            stockById(id: "one") {
              color
              visible
            }
          }
        },
      },
    },
    "#);
    Ok(())
}

#[test]
fn plans_connector_multiple_roots_and_aliases() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          reportTitle
          first: reportText(id: "1")
          second: reportText(id: "2")
          reportServiceHealth
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(REPORTS, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Parallel {
        Fetch(service: "reports_Query_reportServiceHealth_0") {
          {
            reportServiceHealth
          }
        },
        Fetch(service: "reports_Query_reportText_0") {
          {
            first: reportText(id: "1")
            second: reportText(id: "2")
          }
        },
        Fetch(service: "reports_Query_reportTitle_0") {
          {
            reportTitle
          }
        },
      },
    },
    "#);
    Ok(())
}

#[test]
fn plans_connector_list_entity_and_nested_batch() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ plants { name description observations { notes } } }");
    let query_plan = matching_plan(CATALOG, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog_Query_plants_0") {
          {
            plants {
              __typename
              name
              id
            }
          }
        },
        Parallel {
          Flatten(path: "plants.@") {
            Fetch(service: "catalog_Plant_observations_0") {
              {
                ... on Plant {
                  __typename
                  id
                }
              } =>
              {
                ... on Plant {
                  observations {
                    __typename
                    id
                  }
                }
              }
            },
          },
          Flatten(path: "plants.@") {
            Fetch(service: "catalog_Query_plant_0") {
              {
                ... on Plant {
                  __typename
                  id
                }
              } =>
              {
                ... on Plant {
                  description
                }
              }
            },
          },
        },
        Flatten(path: "plants.@.observations.@") {
          Fetch(service: "catalog_Observation_0") {
            {
              ... on Observation {
                __typename
                id
              }
            } =>
            {
              ... on Observation {
                notes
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
fn plans_connector_nested_composite_batch() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document =
        parse_operation("{ a: parcels { first: location } b: parcels { second: location } }");
    let query_plan = matching_plan(BATCH, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "parcels_Query_parcels_0") {
          {
            a: parcels {
              ...a
            }
            b: parcels {
              ...a
            }
          }
          fragment a on Parcel {
            __typename
            code
            depot {
              region
            }
          }
        },
        BatchFetch(service: "parcels_Parcel_0") {
          {
            _e0 {
              paths: [
                "b.@"
              ]
              {
                ... on Parcel {
                  __typename
                  code
                  depot {
                    region
                  }
                }
              }
            }
            _e1 {
              paths: [
                "a.@"
              ]
              {
                ... on Parcel {
                  __typename
                  code
                  depot {
                    region
                  }
                }
              }
            }
          }
          {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on Parcel {
                second: location
              }
            }
            _e1: _entities(representations: $__batch_reps_1) {
              ... on Parcel {
                first: location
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
fn plans_connector_mutation_order() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation {
          recordObservation(plant: "1", notes: "new") { notes }
          clearHealth
        }
        "#,
    );
    let query_plan = matching_plan(CATALOG, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog_Mutation_recordObservation_0") {
          mutation {
            recordObservation(notes: "new", plant: "1") {
              notes
            }
          }
        },
        Fetch(service: "status_Mutation_clearHealth_0") {
          mutation {
            clearHealth
          }
        },
      },
    },
    "#);
    Ok(())
}

#[test]
fn plans_connector_interface_object() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ shelf { id inStock ... on Map { scale } } }");
    let query_plan = matching_plan(LIBRARY, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            shelf {
              __typename
              id
              ... on Map {
                scale
              }
            }
          }
        },
        Flatten(path: "shelf.@") {
          Fetch(service: "directory_Publication_0") {
            {
              ... on Publication {
                __typename
                id
              }
            } =>
            {
              ... on Publication {
                inStock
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
fn plans_connector_interface_object_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ shelf { __typename id room: location } }");
    let query_plan = matching_plan(LIBRARY, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            shelf {
              __typename
              id
            }
          }
        },
        Flatten(path: "shelf.@") {
          Fetch(service: "directory_Publication_location_0") {
            {
              ... on Publication {
                __typename
                id
              }
            } =>
            {
              ... on Publication {
                room: location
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
fn plans_connector_abstract_entity_aliases() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          recent { kind: __typename headline: title }
          screenings { kind: __typename filmmaker: director }
        }
        "#,
    );
    let query_plan = matching_plan(NODES, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "reading") {
          {
            recent {
              __typename
              kind: __typename
              id
            }
            screenings {
              __typename
              kind: __typename
              id
            }
          }
        },
        BatchFetch(service: "nodes_Query_node_0") {
          {
            _e0 {
              paths: [
                "screenings.@"
              ]
              {
                ... on Film {
                  __typename
                  id
                }
              }
            }
            _e1 {
              paths: [
                "recent.@"
              ]
              {
                ... on Book {
                  __typename
                  id
                }
              }
            }
          }
          {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on Film {
                filmmaker: director
              }
            }
            _e1: _entities(representations: $__batch_reps_1) {
              ... on Book {
                headline: title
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
fn plans_connector_abstract_results() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          find(q: "x") {
            ... on Collection { label }
            ... on Librarian { displayName }
          }
          directoryEntries {
            id
            ... on PublicEntry { title }
            ... on StaffEntry { department }
          }
        }
        "#,
    );
    let query_plan = matching_plan(LIBRARY, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Parallel {
        Fetch(service: "search_Query_directoryEntries_0") {
          {
            directoryEntries {
              __typename
              id
              ... on PublicEntry {
                title
              }
              ... on StaffEntry {
                department
              }
            }
          }
        },
        Fetch(service: "search_Query_find_0") {
          {
            find(q: "x") {
              __typename
              ... on Collection {
                label
              }
              ... on Librarian {
                displayName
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
fn plans_connector_virtual_root() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ circulationVersion }");
    let query_plan = matching_plan(LIBRARY, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Fetch(service: "directory_Query_circulationVersion_0") {
        {
          circulationVersion
        }
      },
    },
    "#);
    Ok(())
}

#[test]
fn plans_connector_namespaces() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(r#"{ latestAlert forecast(city: "x") }"#);
    let query_plan = matching_plan(NAMESPACES, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Parallel {
        Fetch(service: "weather_Query_forecast_0") {
          {
            forecast(city: "x")
          }
        },
        Fetch(service: "alerts_Query_latestAlert_0") {
          {
            latestAlert
          }
        },
      },
    },
    "#);
    Ok(())
}

#[test]
fn response_mappings_do_not_contribute_to_entity_keys() {
    use crate::query_planner::connectors::{expand::expand, ConnectorDefinitions, Errors};

    for fixture in CATALOG {
        let original = parse_schema(&read_supergraph(fixture));
        let mut definitions = ConnectorDefinitions::from_supergraph(&original)
            .unwrap()
            .unwrap();
        let catalog = definitions.graphs.get_mut("CATALOG").unwrap();
        let version = catalog.version;
        let errors = || Errors {
            message: Some(Selection::parse("$this.description", version).unwrap()),
            extensions: Some(Selection::parse("extra: $this.name", version).unwrap()),
        };
        let is_success = || Some(Selection::parse("$this.name", version).unwrap());
        let source = Arc::get_mut(catalog.sources.get_mut("catalog").unwrap()).unwrap();
        source.errors = Some(errors());
        source.is_success = is_success();
        let connector = catalog
            .connectors
            .iter_mut()
            .find(|connector| connector.position.field_name.as_deref() == Some("observations"))
            .unwrap();
        let connector = Arc::get_mut(connector).unwrap();
        connector.errors = Some(errors());
        connector.is_success = is_success();
        let (_, synthetic) = expand(&original, &definitions).unwrap();
        assert_eq!(
            synthetic["catalog_Plant_observations_0"].key.as_deref(),
            Some("id")
        );
    }
}

#[test]
fn opaque_spreads_do_not_make_fields_resolvable() {
    use crate::query_planner::{
        connectors::{expand::expand, ConnectorDefinitions},
        state::supergraph_state::{SubgraphName, SupergraphState},
    };

    let original = parse_schema(&read_supergraph(INVENTORY));
    let mut definitions = ConnectorDefinitions::from_supergraph(&original)
        .unwrap()
        .unwrap();
    let graph = definitions.graphs.get_mut("REST").unwrap();
    let stock = graph
        .connectors
        .iter_mut()
        .find(|connector| connector.position.field_name.as_deref() == Some("stock"))
        .unwrap();
    Arc::get_mut(stock).unwrap().selection =
        Selection::parse("id ... $args.filter", graph.version).unwrap();
    let (expanded, _) = expand(&original, &definitions).unwrap();
    let state = SupergraphState::new(&expanded);
    let stock = &state.definitions["Stock"];
    let service = &state.subgraphs_state[&SubgraphName("rest_Query_stock_0".into())];
    assert!(stock.fields()["id"]
        .join_field
        .iter()
        .any(|dir| dir.graph_id.as_ref() == Some(&service.graph_id)));
    assert!(!stock.fields()["color"]
        .join_field
        .iter()
        .any(|dir| dir.graph_id.as_ref() == Some(&service.graph_id)));
}

#[test]
fn derives_nested_composite_batch_key() {
    for fixture in BATCH {
        let planner = Planner::new_from_supergraph(
            &parse_schema(&read_supergraph(fixture)),
            Default::default(),
        )
        .unwrap();
        let connector = &planner.connectors.as_ref().unwrap().synthetic["parcels_Parcel_0"];
        assert_eq!(connector.batch_key, [vec!["code"], vec!["depot", "region"]]);
    }
}

#[test]
fn decodes_unimported_connect_directives() {
    for fixture in NAMESPACES {
        let planner = Planner::new_from_supergraph(
            &parse_schema(&read_supergraph(fixture)),
            Default::default(),
        )
        .unwrap();
        let definitions = planner.connectors.as_ref().unwrap();
        for (graph, source, field, url) in [
            ("WEATHER", "weather", "forecast", "/forecast/{$args.city}"),
            ("ALERTS", "alerts", "latestAlert", "/latest"),
        ] {
            let graph = &definitions.graphs[graph];
            assert_eq!(graph.sources[source].name, source);
            assert_eq!(graph.connectors.len(), 1);
            let connector = &graph.connectors[0];
            assert_eq!(connector.position.field_name.as_deref(), Some(field));
            assert_eq!(connector.source.as_deref(), Some(source));
            assert_eq!(
                connector.http.as_ref().unwrap().url,
                StringTemplate::parse(url, graph.version).unwrap()
            );
        }
    }
}

#[test]
fn decodes_composed_connectors_by_graph_and_coordinate() {
    CATALOG.into_iter().for_each(check_catalog);
}

fn check_catalog(fixture: &str) {
    let planner =
        Planner::new_from_supergraph(&parse_schema(&read_supergraph(fixture)), Default::default())
            .unwrap();
    let connectors = planner.connectors.as_ref().unwrap();
    let catalog = &connectors.graphs["CATALOG"];
    let mapping = |value| Selection::parse(value, catalog.version).unwrap();
    let template = |value| StringTemplate::parse(value, catalog.version).unwrap();
    assert_eq!(catalog.subgraph, "catalog");
    assert_eq!(catalog.version, ConnectVersion::V0_3);
    let storefront = &connectors.graphs["STOREFRONT"];
    assert_eq!(storefront.version, ConnectVersion::V0_2);
    let status = &connectors.graphs["STATUS"];
    assert_eq!(status.version, ConnectVersion::V0_2);
    assert_eq!(
        status.sources["catalog"].http.base_url,
        StringTemplate::parse("https://status.example.com", status.version).unwrap()
    );

    let source = &catalog.sources["catalog"];
    assert_eq!(
        source.http.base_url,
        template("https://catalog.example.com/store?region=eu")
    );
    assert_eq!(source.http.path, Some(mapping("$config.apiPath")));
    assert_eq!(
        source.http.query_params,
        Some(mapping("locale: $config.locale"))
    );
    assert_eq!(source.http.headers[0].name, "x-client-id");
    assert_eq!(
        source.http.headers[0].value,
        HeaderValue::From(HeaderName::from_static("x-shop-id"))
    );
    assert_eq!(source.is_success, Some(mapping("$status->lt(400)")));
    let errors = source.errors.as_ref().unwrap();
    assert_eq!(errors.message, Some(mapping("$.error.detail")));
    assert_eq!(errors.extensions, Some(mapping("upstreamCode: error.code")));

    let find = |ty, field| {
        catalog
            .connectors
            .iter()
            .find(|c| c.position.type_name == ty && c.position.field_name.as_deref() == field)
            .unwrap()
    };
    let plants = find("Query", Some("plants"));
    assert_eq!(plants.selection, mapping("$.items { id: sku name: label }"));
    let http = plants.http.as_ref().unwrap();
    assert_eq!(http.method, ConnectorHttpMethod::Get);
    assert_eq!(http.url, template("/plants?order=name"));
    assert_eq!(http.path, Some(mapping("$args.path")));
    assert_eq!(http.query_params, Some(mapping("limit: $args.limit")));
    let entity = find("Query", Some("plant"));
    assert!(entity.entity);
    assert_eq!(entity.source.as_deref(), Some("catalog"));
    assert_eq!(
        entity.http.as_ref().unwrap().headers[0].value,
        HeaderValue::Value(template("{$env.CATALOG_TOKEN}"))
    );
    assert_eq!(
        find("Plant", Some("observations"))
            .http
            .as_ref()
            .unwrap()
            .url,
        template("/plants/{$this.id}/observations")
    );
    let batch = catalog
        .connectors
        .iter()
        .find(|c| c.position.type_name == "Observation" && c.batch.is_some())
        .unwrap();
    assert_eq!(batch.position.field_name, None);
    assert_eq!(batch.batch.as_ref().unwrap().max_size, Some(25));
    assert_eq!(
        batch.http.as_ref().unwrap().query_params,
        Some(mapping("id: $batch.id"))
    );

    let mutation = find("Mutation", Some("recordObservation"));
    assert_eq!(mutation.is_success, Some(mapping("$status->eq(201)")));
    assert_eq!(
        mutation.errors.as_ref().unwrap().message,
        Some(mapping("$.detail"))
    );
    let http = mutation.http.as_ref().unwrap();
    assert_eq!(http.method, ConnectorHttpMethod::Post);
    assert_eq!(
        http.body,
        Some(mapping("sku: $args.plant notes: $args.notes"))
    );

    assert_eq!(
        http.headers[0].value,
        HeaderValue::Value(template("application/x-www-form-urlencoded"))
    );
    assert_eq!(find("Query", Some("catalogStatus")).selection, mapping("$"));
    let clear_health = status
        .connectors
        .iter()
        .find(|c| c.position.field_name.as_deref() == Some("clearHealth"))
        .unwrap();
    let http = clear_health.http.as_ref().unwrap();
    assert_eq!(http.method, ConnectorHttpMethod::Delete);
    assert_eq!(http.body, None);
    assert_eq!(
        clear_health.selection,
        Selection::parse("$(true)", status.version).unwrap()
    );
    assert!(storefront
        .connectors
        .iter()
        .any(|c| c.position.field_name.as_deref() == Some("catalogStatus")));
    assert!(!planner
        .supergraph()
        .subgraph_endpoint_map
        .contains_key("catalog"));
    assert_eq!(
        connectors.synthetic["catalog_Query_plant_0"].origin_name,
        "catalog"
    );
}

#[test]
fn decodes_v04_virtual_abstract_and_interface_object_connectors() {
    LIBRARY.into_iter().for_each(check_library);
}

fn check_library(fixture: &str) {
    let planner =
        Planner::new_from_supergraph(&parse_schema(&read_supergraph(fixture)), Default::default())
            .unwrap();
    let connectors = planner.connectors.as_ref().unwrap();
    let directory = &connectors.graphs["DIRECTORY"];
    assert_eq!(directory.version, ConnectVersion::V0_4);
    let publication = directory
        .connectors
        .iter()
        .find(|c| c.position.type_name == "Publication" && c.position.field_name.is_none())
        .unwrap();
    assert_eq!(publication.source.as_deref(), Some("directory"));
    assert_eq!(
        publication.selection,
        Selection::parse("id inStock: available", directory.version).unwrap()
    );
    assert_eq!(
        publication.http.as_ref().unwrap().url,
        StringTemplate::parse("/circulation/{$this.id}", directory.version).unwrap()
    );
    let virtual_connector = directory
        .connectors
        .iter()
        .find(|c| c.position.field_name.as_deref() == Some("circulationVersion"))
        .unwrap();
    assert!(virtual_connector.http.is_none());
    assert_eq!(
        virtual_connector
            .selection
            .apply_to(&json!(null), &variables([]), &mut 0)
            .unwrap(),
        Some(json!("v1"))
    );
    let search = &connectors.graphs["SEARCH"];
    let collection = json!({"category": "collection", "id": "c", "title": "Plants"});
    let librarian = json!({"category": "staff", "id": "s", "name": "Ellis"});
    let public = json!({"category": "public", "id": "p", "title": "Secretary"});
    let staff = json!({"category": "staff", "id": "t", "department": "Archives"});
    for (field, url, input, expected) in [
        (
            "find",
            "/find",
            json!({"matches": [collection, librarian]}),
            json!([{"__typename": "Collection", "id": "c", "label": "Plants"}, {"__typename": "Librarian", "id": "s", "displayName": "Ellis"}]),
        ),
        (
            "directoryEntries",
            "/entries",
            json!([public, staff]),
            json!([{"__typename": "PublicEntry", "id": "p", "title": "Secretary"}, {"__typename": "StaffEntry", "id": "t", "department": "Archives"}]),
        ),
    ] {
        let connector = search
            .connectors
            .iter()
            .find(|c| c.position.field_name.as_deref() == Some(field))
            .unwrap();
        assert_eq!(
            connector.http.as_ref().unwrap().url,
            StringTemplate::parse(url, search.version).unwrap()
        );
        assert_eq!(
            connector
                .selection
                .apply_to(&input, &variables([]), &mut 0)
                .unwrap(),
            Some(expected)
        );
    }
    assert!(!connectors.graphs.contains_key("CATALOG"));
}

#[test]
fn decodes_report_error_scopes_and_header_overrides() {
    let planner =
        Planner::new_from_supergraph(&parse_schema(&read_supergraph(REPORTS)), Default::default())
            .unwrap();
    let reports = &planner.connectors.as_ref().unwrap().graphs["REPORTS"];
    let mapping = |value| Selection::parse(value, reports.version).unwrap();
    let template = |value| StringTemplate::parse(value, reports.version).unwrap();
    let source = &reports.sources["reports"];
    let source_errors = source.errors.as_ref().unwrap();
    assert_eq!(source_errors.message, Some(mapping("$.problem.title")));
    assert_eq!(
        source_errors.extensions,
        Some(mapping("region: $config.region"))
    );
    let find = |field| {
        reports
            .connectors
            .iter()
            .find(|c| c.position.field_name.as_deref() == Some(field))
            .unwrap()
    };
    let source_only = find("reportTitle");
    assert_eq!(source_only.source.as_deref(), Some("reports"));
    assert!(source_only.errors.is_none());
    let both = find("reportText");
    assert_eq!(both.source.as_deref(), Some("reports"));
    let field_errors = both.errors.as_ref().unwrap();
    assert_eq!(field_errors.message, Some(mapping("$.problem.detail")));
    assert_eq!(
        field_errors.extensions,
        Some(mapping("statusCode: $status"))
    );
    let http = both.http.as_ref().unwrap();
    assert_eq!(http.url, template("/reports/{$args.id}/text"));
    assert_eq!(both.selection, mapping("$"));
    assert_eq!(source.http.headers[0].name, "x-region");
    assert_eq!(
        source.http.headers[0].value,
        HeaderValue::Value(template("{$config.region}"))
    );
    assert_eq!(source.http.headers[1].name, "x-tenant");
    assert_eq!(
        source.http.headers[1].value,
        HeaderValue::Value(template("{$context.tenant}"))
    );
    for (name, value) in [
        ("accept", HeaderValue::Value(template("text/plain"))),
        (
            "x-tenant",
            HeaderValue::From(HeaderName::from_static("x-customer")),
        ),
        (
            "x-correlation",
            HeaderValue::Value(template("{$request.headers.'x-correlation-id'->first}")),
        ),
        (
            "x-api-key",
            HeaderValue::Value(template("{$env.REPORTS_KEY}")),
        ),
    ] {
        assert!(http
            .headers
            .iter()
            .any(|header| header.name == name && header.value == value));
    }
    let connect_only = find("reportServiceHealth");
    assert!(connect_only.source.is_none());
    assert_eq!(
        connect_only.errors.as_ref().unwrap().message,
        Some(mapping("$.reason"))
    );
    assert_eq!(connect_only.selection, mapping("$.healthy"));
    assert_eq!(
        connect_only.http.as_ref().unwrap().headers[0].value,
        HeaderValue::Value(template("application/health+json"))
    );
}

#[test]
fn decodes_every_graph_and_keeps_repeatable_applications() {
    for catalog in CATALOG.map(read_supergraph) {
        assert!(catalog.contains("graphs: [STATUS, STOREFRONT]"));
        let planner =
            Planner::new_from_supergraph(&parse_schema(&catalog), Default::default()).unwrap();
        let connectors = planner.connectors.as_ref().unwrap();
        for graph in ["CATALOG", "STATUS", "STOREFRONT"] {
            assert_eq!(
                connectors.graphs[graph]
                    .connectors
                    .iter()
                    .filter(|c| c.position.field_name.as_deref() == Some("catalogStatus"))
                    .count(),
                1
            );
        }
        let type_connectors = connectors.graphs["CATALOG"]
            .connectors
            .iter()
            .filter(|c| c.position.type_name == "Observation" && c.position.field_name.is_none())
            .collect::<Vec<_>>();
        assert_eq!(type_connectors.len(), 2);
        assert!(type_connectors.iter().any(|c| c.batch.is_some()));
        assert!(type_connectors.iter().any(|c| c.http.as_ref().unwrap().url
            == StringTemplate::parse("/observation/{$this.reference}", ConnectVersion::V0_3)
                .unwrap()));
    }
}

#[test]
fn decodes_single_header_object() {
    for catalog in CATALOG.map(read_supergraph) {
        let sdl = catalog.replace(
            r#"headers: [{name: "x-client-id", from: "x-shop-id"}]"#,
            r#"headers: {name: "x-client-id", from: "x-shop-id"}"#,
        );
        assert_ne!(sdl, catalog);
        let planner =
            Planner::new_from_supergraph(&parse_schema(&sdl), Default::default()).unwrap();
        let headers = &planner.connectors.as_ref().unwrap().graphs["CATALOG"].sources["catalog"]
            .http
            .headers;
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].name, "x-client-id");
        assert_eq!(
            headers[0].value,
            HeaderValue::From(HeaderName::from_static("x-shop-id"))
        );
    }
}

#[test]
fn invalid_mapping_expressions_fail_load_with_coordinate_and_argument() {
    let catalogs = CATALOG.map(read_supergraph);
    for (original, invalid, coordinate, argument) in [
        (
            "$.items { id: sku name: label }",
            "$args.ids[0]",
            "Query.plants @http (catalog)",
            "selection",
        ),
        (
            "/plants?order=name",
            "/plants/{$args.limit",
            "Query.plants @http (catalog)",
            "http.GET",
        ),
        (
            "$config.apiPath",
            "$config.apiPath --- 'v1'",
            "schema @rest__source (catalog)",
            "http.path",
        ),
        (
            "limit: $args.limit",
            "limit: $args.limit | 10",
            "Query.plants @http (catalog)",
            "http.queryParams",
        ),
        (
            "sku: $args.plant notes: $args.notes",
            "sku: $.plant[0]",
            "Mutation.recordObservation @http (catalog)",
            "http.body",
        ),
        (
            "{$env.CATALOG_TOKEN}",
            "{$env.CATALOG_TOKEN->default(1: 2)}",
            "Query.plant @http (catalog)",
            "headers[0].value",
        ),
        (
            "https://catalog.example.com/store?region=eu",
            "https://catalog.example.com/{$config.site",
            "schema @rest__source (catalog)",
            "http.baseURL",
        ),
        (
            "$.error.detail",
            "$.error.detail > reason",
            "schema @rest__source (catalog)",
            "errors.message",
        ),
        (
            "upstreamCode: error.code",
            "upstreamCode: error.code[0]",
            "schema @rest__source (catalog)",
            "errors.extensions",
        ),
        (
            "$status->eq(201)",
            "$status->eq(201: true)",
            "Mutation.recordObservation @http (catalog)",
            "isSuccess",
        ),
    ] {
        for catalog in &catalogs {
            let sdl = catalog.replace(original, invalid);
            assert_ne!(&sdl, catalog, "{argument}");
            let error = Planner::new_from_supergraph(&parse_schema(&sdl), Default::default())
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains(coordinate), "{error}");
            assert!(error.contains(argument), "{error}");
            assert!(error.contains("byte"), "{error}");
        }
    }
}

#[test]
fn validates_connector_urls_at_load() {
    CATALOG.into_iter().for_each(check_urls);
}

fn check_urls(fixture: &str) {
    let catalog = read_supergraph(fixture);
    let base = "https://catalog.example.com/store?region=eu";
    let sdl = |before: &str, after: &str| {
        assert!(catalog.contains(before));
        parse_schema(&catalog.replace(before, after))
    };
    for base_url in [
        "{$env.BASE_URL}",
        "https://{$env.host}:{$config.port}/store",
        "https://catalog.example.com/@store?user=@warehouse",
        "https://user@catalog.example.com",
        "https://user@{$env.host}/store",
    ] {
        Planner::new_from_supergraph(&sdl(base, base_url), Default::default()).unwrap();
    }
    Planner::new_from_supergraph(
        &sdl(
            "https://catalog.example.com/status",
            "https://user@catalog.example.com/status",
        ),
        Default::default(),
    )
    .unwrap();
    for (before, after, coordinate, reason) in [
        (
            base,
            "https://{$args.host}/store",
            "schema @rest__source (catalog)",
            "$config and $env",
        ),
        (
            base,
            "ftp://catalog.example.com",
            "schema @rest__source (catalog)",
            "HTTP(S)",
        ),
        (
            base,
            "https://catalog.example.com/%2E./store",
            "schema @rest__source (catalog)",
            "dot segments",
        ),
        (
            "/plants?order=name",
            "https://other.example.com/plants",
            "Query.plants @http (catalog)",
            "relative",
        ),
        (
            "/plants?order=name",
            "/plants/../observations",
            "Query.plants @http (catalog)",
            "dot segments",
        ),
        (
            "https://catalog.example.com/status",
            "https://{$env.host}/status",
            "Query.catalogStatus @http (catalog)",
            "static",
        ),
    ] {
        let error = Planner::new_from_supergraph(&sdl(before, after), Default::default())
            .err()
            .expect(after)
            .to_string();
        assert!(
            error.contains(coordinate) && error.contains(reason),
            "{error}"
        );
    }
}

#[test]
fn loads_supergraph_with_unknown_connector_method() {
    for catalog in CATALOG.map(read_supergraph) {
        let selection = "$.items { id: sku name: label }";
        assert!(catalog.contains(selection));
        let document =
            parse_schema(&catalog.replace(selection, "$.items { id: sku name: label->id }"));
        assert!(Planner::new_from_supergraph(&document, Default::default()).is_ok());
    }
}

#[test]
fn invalid_connector_declarations_fail_load_with_coordinates() {
    let catalogs = CATALOG.map(read_supergraph);
    for (valid, invalid, coordinate, reason) in [
        (
            r#"id: "plantBySku""#,
            r#"id: "private-marker""#,
            "Query.plant @http (catalog)",
            "id must be a GraphQL name",
        ),
        (
            "type Plant",
            "interface Plant",
            "Query.plants @http (catalog)",
            "abstract type Plant requires Connect v0.4",
        ),
        (
            r#"source: "catalog", http: {GET: "/plants/{$this.id}/observations"}, selection: "id""#,
            r#"source: "missing", http: {GET: "/"}, selection: "{""#,
            "Plant.observations",
            "unknown source missing",
        ),
        (
            r#"source: "catalog", http: {GET: "/plants/{$this.id}/observations"}"#,
            r#"source: "missing", http: {GET: "/", POST: "/"}, batch: {maxSize: 0}"#,
            "Plant.observations",
            "exactly one HTTP method",
        ),
        (
            r#"source: "catalog", http: {GET: "/plants/{$this.id}/observations"}"#,
            r#"source: "missing""#,
            "Plant.observations",
            "http is required before connect v0.4",
        ),
        (
            r#"name: "x-client-id", from: "x-shop-id""#,
            r#"name: "Proxy-Connection""#,
            "schema @rest__source (catalog)",
            "header is reserved for the HTTP transport",
        ),
        (
            r#"source: "catalog", http: {GET: "/plants/{$this.id}/observations"}, selection: "id""#,
            r#"http: {GET: "/", headers: [{name: "x", value: "{"}, {name: "connection"}]}, selection: "{""#,
            "Plant.observations",
            "http.headers[0].value: unterminated template expression at byte 0",
        ),
        (
            r#"as: "rest", import:"#,
            r#"as: "not-a-namespace", import:"#,
            "schema @link(connect) (catalog)",
            "must be a namespace name",
        ),
        (
            r#"{name: "@connect", as: "@http"}"#,
            r#"{name: "@connect", as: "http"}"#,
            "schema @link(connect) (catalog)",
            "directive import must start with @",
        ),
        (
            r#"import: ["@connect"]"#,
            r#"import: ["@connect", "@connect"]"#,
            "schema @link(connect) (storefront)",
            "duplicate import of @connect",
        ),
        (
            r#"import: ["@connect"]"#,
            r#"import: ["@connect", {name: "@source", as: "@connect"}]"#,
            "schema @link(connect) (storefront)",
            "source and connect must have distinct directive names",
        ),
        (
            "type Observation",
            "type Observation @join__directive(graphs: [CATALOG], name: \"rest__source\")",
            "Observation @rest__source (catalog)",
            "source must be declared on the schema",
        ),
        (
            "@link(url: \"https://specs.apollo.dev/connect/v0.3\", for: EXECUTION)",
            "@link(url: \"https://specs.apollo.dev/connect/v0.3\", for: EXECUTION) @join__directive(graphs: [CATALOG], name: \"http\")",
            "schema @http (catalog)",
            "connect must be declared on a type or field",
        ),
        (
            "@link(url: \"https://specs.apollo.dev/connect/v0.3\", for: EXECUTION)",
            "@link(url: \"https://specs.apollo.dev/connect/v0.3\", for: EXECUTION) @join__directive(graphs: [CATALOG], name: \"rest__source\", args: {name: \"catalog\", http: {baseURL: \"https://duplicate.example.com\"}})",
            "schema @rest__source (catalog)",
            "duplicate source catalog",
        ),
        (
            r#"http: {GET: "/observation/{$this.reference}"}, "#,
            "",
            "Observation @http (catalog)",
            "http is required before connect v0.4",
        ),
        (
            r#"path: "$args.path""#,
            r#"path: ["v1"]"#,
            "Query.plants @http (catalog)",
            "string",
        ),
        (
            r#"queryParams: "limit: $args.limit""#,
            r#"queryParams: {limit: 1}"#,
            "Query.plants",
            "string",
        ),
        (
            r#"selection: "$.items { id: sku name: label }""#,
            r#"selection: PLANTS"#,
            "Query.plants",
            "enum",
        ),
        (
            r#"GET: "/plants?order=name""#,
            r#"GET: "/plants", POST: "/plants""#,
            "Query.plants",
            "exactly one HTTP method",
        ),
        (
            r#"name: "x-client-id", from: "x-shop-id""#,
            r#"name: "x-client-id""#,
            "schema",
            "exactly one of from or value",
        ),
        (
            r#"name: "x-client-id", from: "x-shop-id""#,
            r#"name: "CoNnEcTiOn", value: "close""#,
            "schema @rest__source (catalog)",
            "reserved",
        ),
        (
            r#"name: "x-client-id", from: "x-shop-id""#,
            r#"name: "content-type", from: "x-shop-id""#,
            "schema @rest__source (catalog)",
            "does not support from",
        ),
        (
            r#"name: "x-client-id", from: "x-shop-id""#,
            r#"name: "accept", from: "x-shop-id""#,
            "schema @rest__source (catalog)",
            "does not support from",
        ),
        (
            r#"name: "x-client-id", from: "x-shop-id""#,
            r#"name: "host", from: "x-shop-id""#,
            "schema @rest__source (catalog)",
            "does not support from",
        ),
        ("maxSize: 25", "maxSize: 0", "Observation", "positive"),
        (
            "batch: {maxSize: 25}",
            "batch: [25]",
            "Observation",
            "object",
        ),
        (
            "maxSize: 25",
            "maxSize: 25, maxSize: 50",
            "Observation",
            "duplicate object field",
        ),
        (
            "graphs: [STATUS, STOREFRONT]",
            "graphs: [STATUS, MISSING]",
            "Query.catalogStatus @connect (MISSING)",
            "unknown graph",
        ),
        (
            r#"source: "catalog", http: {GET: "/plants/{$this.id}/observations"}"#,
            r#"source: "unknown", http: {GET: "/plants/{$this.id}/observations"}"#,
            "Plant.observations",
            "unknown source",
        ),
        (
            "graphs: [STATUS]",
            "graphs: [MISSING]",
            "schema @link(connect) (MISSING)",
            "unknown graph",
        ),
        (
            "connect/v0.2",
            "connect/v0.9",
            "schema @link(connect) (status)",
            "unsupported connect version v0.9",
        ),
        (
            "connect/v0.2",
            "connect/v0.2?key=private-marker",
            "schema @link(connect) (status)",
            "unsupported connect version",
        ),
        (
            "maxSize: 25",
            r#"maxSize: "private-marker, expected nothing""#,
            "Observation",
            "invalid value, expected i32",
        ),
    ] {
        for catalog in &catalogs {
            assert!(catalog.contains(valid), "missing fixture value {valid}");
            let document = parse_schema(&catalog.replacen(valid, invalid, 1));
            let error = Planner::new_from_supergraph(&document, Default::default())
                .err()
                .expect(invalid)
                .to_string();
            assert!(
                error.contains(coordinate) && error.contains(reason),
                "{error}"
            );
            assert!(!error.contains("private-marker"), "{error}");
        }
    }
}
