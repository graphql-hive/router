use serde_json::{json, Value};

use crate::{
    defer::send_deferred,
    testkit::{ClientResponseExt, TestRouter},
};

#[ntex::test]
async fn should_resolve_entity_keys_and_fields_for_each_list_item() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/catalog/supergraph.graphql
            error_masking:
              all:
                enabled: false
            "#,
        )
        .with_subgraphs_url(server.url())
        .with_subgraph_origins(super::CATALOG_ORIGINS)
        .build()
        .start()
        .await;
    let plants = server.mock("GET", "/store/plants")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("region".into(), "eu".into()),
            mockito::Matcher::UrlEncoded("order".into(), "name".into()),
            mockito::Matcher::UrlEncoded("limit".into(), "10".into()),
        ]))
        .with_body(r#"{"items":[{"sku":1,"label":"Rose"},{"sku":"iris","label":"Iris"},{"sku":"iris","label":"Iris"}]}"#)
        .create_async().await;
    let rose = server
        .mock("GET", "/store/plants/1?region=eu")
        .with_body(r#"{"sku":1,"description":"Thorns"}"#)
        .create_async()
        .await;
    let iris = server
        .mock("GET", "/store/plants/iris?region=eu")
        .with_status(404)
        .with_body(r#"{"error":{"detail":"No description"}}"#)
        .create_async()
        .await;
    let rose_observations = server
        .mock("GET", "/store/plants/1/observations?region=eu")
        .with_body(r#"[{"id":"o1"},{"id":"o2"}]"#)
        .create_async()
        .await;
    let iris_observations = server
        .mock("GET", "/store/plants/iris/observations?region=eu")
        .with_body("[]")
        .create_async()
        .await;
    let body = router
        .send_graphql_request(
            "{ garden: plants { id details: description visits: observations { id } } }",
            None,
            None,
        )
        .await
        .string_body()
        .await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["data"],
        json!({"garden":[
            {"id":"1","details":"Thorns","visits":[{"id":"o1"},{"id":"o2"}]},
            {"id":"iris","details":null,"visits":[]},
            {"id":"iris","details":null,"visits":[]}
        ]}),
        "{body}"
    );
    let errors = body["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2, "{body}");
    for (error, index) in errors.iter().zip([1, 2]) {
        assert_eq!(error["path"], json!(["garden", index]));
        assert_eq!(error["message"], "No description");
        assert_eq!(
            error["extensions"]["connector"]["coordinate"],
            "catalog:Query.plant[0]"
        );
    }
    for mock in [plants, rose, iris, rose_observations, iris_observations] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn should_log_one_error_for_a_fetch_with_failed_entity_calls() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .capture_logs()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/catalog/supergraph.graphql
            log: { format: json, filter: 'info,router::executor=debug' }
            "#,
        )
        .with_subgraphs_url(server.url())
        .with_subgraph_origins(super::CATALOG_ORIGINS)
        .build()
        .start()
        .await;
    let plants = server
        .mock("GET", "/store/plants")
        .match_query(mockito::Matcher::Any)
        .with_body(r#"{"items":[{"sku":1},{"sku":2},{"sku":"iris"}]}"#)
        .create_async()
        .await;
    let down = server
        .mock(
            "GET",
            mockito::Matcher::Regex("^/store/plants/[12]\\?region=eu$".into()),
        )
        .with_status(503)
        .expect(2)
        .create_async()
        .await;
    // a client error is the api answering, not a failed fetch
    let iris = server
        .mock("GET", "/store/plants/iris?region=eu")
        .with_status(404)
        .create_async()
        .await;
    let body = router
        .send_graphql_request("{ plants { id description } }", None, None)
        .await
        .string_body()
        .await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["errors"].as_array().unwrap().len(), 3, "{body}");
    let logs = router.logs();
    let failed = logs
        .lines_json
        .iter()
        .filter(|log| {
            log.get("message")
                .is_some_and(|message| message == "connector fetch failed")
        })
        .collect::<Vec<_>>();
    assert_eq!(failed.len(), 1, "{failed:?}");
    let failed = failed[0];
    assert_eq!(failed["level"], "ERROR");
    assert_eq!(failed["target"], "router::graphql_execution");
    assert_eq!(failed["subgraph"], "catalog");
    assert_eq!(failed["connector_source"], "catalog");
    assert_eq!(failed["coordinate"], "catalog:Query.plant[0]");
    assert_eq!(failed["failure"], "Status");
    assert_eq!(failed["http_status"], 503);
    assert_eq!(failed["failed_calls"], 2);
    let rejected = logs
        .by_message("connector response rejected")
        .expect("rejected response log");
    assert_eq!(rejected["target"], "router::executor");
    assert_eq!(rejected["reason"], "is_success");
    for mock in [plants, down, iris] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn should_call_once_for_the_same_field_under_two_aliases() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/catalog/supergraph.graphql
            error_masking:
              all:
                enabled: false
            "#,
        )
        .with_subgraphs_url(server.url())
        .with_subgraph_origins(super::CATALOG_ORIGINS)
        .build()
        .start()
        .await;
    let plants = server
        .mock("GET", "/store/plants")
        .match_query(mockito::Matcher::Any)
        .with_body(r#"{"items":[{"sku":"rose","label":"Rose"}]}"#)
        .create_async()
        .await;
    let observations = server
        .mock("GET", "/store/plants/rose/observations?region=eu")
        .with_body(r#"[{"id":"o1"}]"#)
        .expect(1)
        .create_async()
        .await;
    let body = router
        .send_graphql_request(
            "{ plants { a: observations { id } b: observations { id } } }",
            None,
            None,
        )
        .await
        .string_body()
        .await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body,
        json!({"data":{"plants":[{"a":[{"id":"o1"}],"b":[{"id":"o1"}]}]}})
    );
    plants.assert_async().await;
    observations.assert_async().await;
}

#[ntex::test]
async fn should_chunk_unique_batch_keys_and_fill_omissions_with_null() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/catalog/supergraph.graphql
            error_masking:
              all:
                enabled: false
            "#,
        )
        .with_subgraphs_url(server.url())
        .with_subgraph_origins(super::CATALOG_ORIGINS)
        .build()
        .start()
        .await;
    let plants = server
        .mock("GET", "/store/plants")
        .match_query(mockito::Matcher::Any)
        .with_body(r#"{"items":[{"sku":"rose","label":"Rose"}]}"#)
        .create_async()
        .await;
    let ids = (1..=26).chain([1, 2, 26]).collect::<Vec<_>>();
    let visits = server
        .mock("GET", "/store/plants/rose/observations?region=eu")
        .with_body(
            json!(ids
                .iter()
                .map(|id| json!({"id": id.to_string()}))
                .collect::<Vec<_>>())
            .to_string(),
        )
        .create_async()
        .await;
    let first_query = (1..=25).map(|id| format!("&id={id}")).collect::<String>();
    let first = server
        .mock(
            "GET",
            format!("/store/observations?region=eu{first_query}").as_str(),
        )
        .with_body(
            json!((1..=25)
                .rev()
                .filter(|&id| id != 2)
                .map(|id| json!({"id": id.to_string(), "notes": format!("note {id}")}))
                .collect::<Vec<_>>())
            .to_string(),
        )
        .create_async()
        .await;
    let second = server
        .mock("GET", "/store/observations?region=eu&id=26")
        .with_body(r#"[{"id":"unrequested","notes":"ignore"},{"id":"26","notes":"note 26"}]"#)
        .create_async()
        .await;
    let body = router
        .send_graphql_request(
            "{ plants { visits: observations { id note: notes } } }",
            None,
            None,
        )
        .await
        .string_body()
        .await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["data"]["plants"][0]["visits"],
        json!(ids
            .iter()
            .map(|id| json!({
                "id": id.to_string(), "note": (*id != 2).then(|| format!("note {id}")),
            }))
            .collect::<Vec<_>>()),
        "{body}"
    );
    assert!(body.get("errors").is_none(), "{body}");
    for mock in [plants, visits, first, second] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn should_report_each_entity_of_a_failed_batch_chunk() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .capture_logs()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/catalog/supergraph.graphql
            error_masking:
              all:
                enabled: false
            log: { format: json, filter: 'info,router::executor=debug' }
            "#,
        )
        .with_subgraphs_url(server.url())
        .with_subgraph_origins(super::CATALOG_ORIGINS)
        .build()
        .start()
        .await;
    let plants = server
        .mock("GET", "/store/plants")
        .match_query(mockito::Matcher::Any)
        .with_body(r#"{"items":[{"sku":"rose","label":"Rose"}]}"#)
        .create_async()
        .await;
    let ids = (1..=26).chain([1, 26]).collect::<Vec<_>>();
    let visits = server
        .mock("GET", "/store/plants/rose/observations?region=eu")
        .with_body(
            json!(ids
                .iter()
                .map(|id| json!({"id": id.to_string()}))
                .collect::<Vec<_>>())
            .to_string(),
        )
        .create_async()
        .await;
    let first_query = (1..=25).map(|id| format!("&id={id}")).collect::<String>();
    let first = server
        .mock(
            "GET",
            format!("/store/observations?region=eu{first_query}").as_str(),
        )
        .with_body(
            json!((1..=25)
                .filter(|&id| id != 2)
                .map(|id| json!({"id": id.to_string(), "notes": format!("note {id}")}))
                .collect::<Vec<_>>())
            .to_string(),
        )
        .create_async()
        .await;
    let second = server
        .mock("GET", "/store/observations?region=eu&id=26")
        .with_status(500)
        .with_body("{}")
        .expect(1)
        .create_async()
        .await;
    let body = router
        .send_graphql_request(
            "{ plants { visits: observations { id note: notes } } }",
            None,
            None,
        )
        .await
        .string_body()
        .await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["data"]["plants"][0]["visits"],
        json!(ids
            .iter()
            .map(|id| json!({
                "id": id.to_string(), "note": (*id != 2 && *id != 26).then(|| format!("note {id}")),
            }))
            .collect::<Vec<_>>()),
        "{body}"
    );
    // the omitted id 2 is a silent null, both positions of the failed id 26 get an error
    let errors = body["errors"].as_array().unwrap();
    assert_eq!(
        errors
            .iter()
            .map(|error| &error["path"])
            .collect::<Vec<_>>(),
        [
            &json!(["plants", 0, "visits", 25]),
            &json!(["plants", 0, "visits", 27]),
        ],
        "{body}"
    );
    for error in errors {
        assert_eq!(error["extensions"]["code"], "CONNECTOR_FETCH");
    }
    let logs = router.logs();
    let missing = logs
        .by_message("connector batch response is missing items")
        .expect("missing items log");
    assert_eq!(missing["target"], "router::executor");
    assert_eq!(missing["missing_count"], 1);
    let failed = logs
        .by_message("connector fetch failed")
        .expect("fetch failure log");
    assert_eq!(failed["http_status"], 500);
    assert_eq!(failed["failed_calls"], 1);
    for mock in [plants, visits, first, second] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn should_dedupe_nested_composite_batch_keys_across_entity_aliases() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            traffic_shaping:
              all: { dedupe_enabled: false }
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/batch/supergraph.graphql
            error_masking:
              all:
                enabled: false
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let parcels = server.mock("GET", "/parcels")
        .with_body(r#"[{"code":1,"depot":{"region":"east"}},{"code":"1","depot":{"region":"west"}},{"code":"1","depot":{"region":"east"}}]"#)
        .expect(2)
        .create_async().await;
    let tracking = server.mock("POST", "/tracking")
        .match_body(mockito::Matcher::Json(json!({"keys":[{"code":"1","depot":{"region":"east"}},{"code":"1","depot":{"region":"west"}}]})))
        .with_body(r#"[{"code":1,"depot":{"region":"west"},"location":"truck"},{"code":1,"depot":{"region":"east"},"location":"warehouse"}]"#)
        .create_async().await;
    let body = router
        .send_graphql_request(
            "{ a: parcels { first: location } b: parcels { second: location } }",
            None,
            None,
        )
        .await;
    insta::assert_snapshot!(body.json_body_string_pretty().await, @r#"
    {
      "data": {
        "a": [
          {
            "first": "warehouse"
          },
          {
            "first": "truck"
          },
          {
            "first": "warehouse"
          }
        ],
        "b": [
          {
            "second": "warehouse"
          },
          {
            "second": "truck"
          },
          {
            "second": "warehouse"
          }
        ]
      }
    }
    "#);
    parcels.assert_async().await;
    tracking.assert_async().await;
}

#[ntex::test]
async fn should_match_inaccessible_id_batch_keys() {
    let mut server = mockito::Server::new_async().await;
    let supergraph = tempfile::NamedTempFile::with_suffix(".graphql").unwrap();
    std::fs::write(
        supergraph.path(),
        include_str!("../../../bin/router/src/query_planner/tests/fixtures/connectors/batch/supergraph.graphql")
            .replace(
                "  @link(url: \"https://specs.apollo.dev/connect/v0.3\", for: EXECUTION)",
                "  @link(url: \"https://specs.apollo.dev/inaccessible/v0.2\", for: SECURITY)\n  @link(url: \"https://specs.apollo.dev/connect/v0.3\", for: EXECUTION)",
            )
            .replace("code: ID!", "code: ID! @inaccessible")
            + "\ndirective @inaccessible on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION\n",
    )
    .unwrap();
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {}
            error_masking:
              all:
                enabled: false
            "#,
            supergraph.path().display()
        ))
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let parcels = server
        .mock("GET", "/parcels")
        .with_body(r#"[{"code":1,"depot":{"region":"east"}}]"#)
        .create_async()
        .await;
    let tracking = server
        .mock("POST", "/tracking")
        .with_body(r#"[{"code":"1","depot":{"region":"east"},"location":"truck"}]"#)
        .create_async()
        .await;
    let body = router
        .send_graphql_request("{ parcels { location } }", None, None)
        .await
        .string_body()
        .await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body, json!({"data":{"parcels":[{"location":"truck"}]}}));
    parcels.assert_async().await;
    tracking.assert_async().await;
}

#[ntex::test]
async fn should_report_a_batch_http_failure_for_each_entity() {
    assert_connector_batch_failure(500, "{}", "CONNECTOR_FETCH").await;
}

#[ntex::test]
async fn should_report_a_non_array_batch_mapping_for_each_entity() {
    assert_connector_batch_failure(
        200,
        r#"{"code":"1","depot":{"region":"east"},"location":"truck"}"#,
        "CONNECTOR_RESPONSE_INVALID",
    )
    .await;
}

async fn assert_connector_batch_failure(status: usize, upstream_body: &str, code: &str) {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/batch/supergraph.graphql
            error_masking:
              all:
                enabled: false
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let parcels = server
        .mock("GET", "/parcels")
        .with_body(
            r#"[{"code":"1","depot":{"region":"east"}},{"code":"2","depot":{"region":"west"}}]"#,
        )
        .create_async()
        .await;
    let tracking = server
        .mock("POST", "/tracking")
        .with_status(status)
        .with_body(upstream_body)
        .create_async()
        .await;
    let body = router
        .send_graphql_request("{ parcels { location } }", None, None)
        .await
        .string_body()
        .await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["data"],
        json!({"parcels":[{"location":null},{"location":null}]})
    );
    let errors = body["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2, "{body}");
    for (index, error) in errors.iter().enumerate() {
        assert_eq!(error["path"], json!(["parcels", index]), "{body}");
        assert_eq!(error["extensions"]["code"], code);
    }
    parcels.assert_async().await;
    tracking.assert_async().await;
}

#[ntex::test]
async fn should_resolve_v04_abstract_entities_through_batch_fetch_aliases() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/nodes/supergraph.graphql
            error_masking:
              all:
                enabled: false
            "#,
        )
        .with_subgraphs_url(server.url())
        .with_subgraph_origins(super::NODES_ORIGINS)
        .build()
        .start()
        .await;
    let reading = server.mock("POST", "/")
        .with_header("content-type", "application/json")
        .with_body(r#"{"data":{"recent":[{"__typename":"Book","id":"book"}],"screenings":[{"__typename":"Film","id":"film"},{"__typename":"Film","id":"missing"}]}}"#)
        .create_async().await;
    let book = server
        .mock("GET", "/book")
        .with_body(r#"{"id":"book","kind":"book","title":"Atlas"}"#)
        .create_async()
        .await;
    let film = server
        .mock("GET", "/film")
        .with_body(r#"{"id":"film","kind":"film","director":"River"}"#)
        .create_async()
        .await;
    let missing = server
        .mock("GET", "/missing")
        .with_status(404)
        .with_body("{}")
        .create_async()
        .await;
    let body = router.send_graphql_request("{ recent { kind: __typename headline: title } screenings { kind: __typename filmmaker: director } }", None, None).await.string_body().await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["data"],
        json!({"recent":[{"kind":"Book","headline":"Atlas"}],"screenings":[{"kind":"Film","filmmaker":"River"},{"kind":"Film","filmmaker":null}]}),
        "{body}"
    );
    assert_eq!(body["errors"].as_array().unwrap().len(), 1);
    assert_eq!(body["errors"][0]["path"], json!(["screenings", 1]));
    assert_eq!(
        body["errors"][0]["extensions"]["connector"]["coordinate"],
        "nodes:Query.node[0]"
    );
    for mock in [reading, book, film, missing] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn should_reject_abstract_results_without_a_mapped_typename() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .capture_logs()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/nodes/supergraph.graphql
            error_masking:
              all:
                enabled: false
            log: { format: json, filter: 'info,router::executor=debug' }
            "#,
        )
        .with_subgraphs_url(server.url())
        .with_subgraph_origins(super::NODES_ORIGINS)
        .build()
        .start()
        .await;
    let nodes = server
        .mock("GET", "/")
        .with_body(r#"[{"id":"film","kind":"film"},{"id":"book","kind":"book"}]"#)
        .expect(4)
        .create_async()
        .await;
    let film = server.mock("GET", "/film").expect(0).create_async().await;

    let body = router
        .send_graphql_request("{ nodes { id } }", None, None)
        .await
        .string_body()
        .await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body,
        json!({"data":{"nodes":[{"id":"film"},{"id":"book"}]}}),
        "{body}"
    );

    for query in [
        "{ nodes { id ... on Film { director } } }",
        "{ nodes { id __typename } }",
        "{ nodes { id kind: __typename } }",
    ] {
        let body = router
            .send_graphql_request(query, None, None)
            .await
            .string_body()
            .await;
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["data"], json!({"nodes":[null,null]}), "{body}");
        let errors = body["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 2, "{body}");
        for (error, index) in errors.iter().zip([0, 1]) {
            assert_eq!(error["path"], json!(["nodes", index]), "{body}");
            assert_eq!(
                error["message"],
                "Connector nodes:Query.nodes[0] returned an object of type Node without __typename. Map __typename in the connector selection to one of: Book, Film",
                "{body}"
            );
            assert_eq!(error["extensions"]["code"], "CONNECTOR_RESPONSE_INVALID");
            assert_eq!(error["extensions"]["service"], "nodes", "{body}");
        }
    }
    let unresolved = router
        .logs()
        .lines_json
        .into_iter()
        .filter(|log| {
            log.get("message").is_some_and(|message| {
                message == "connector response has unresolved abstract types"
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(unresolved.len(), 3, "{unresolved:?}");
    for log in unresolved {
        assert_eq!(log["target"], "router::executor");
        assert_eq!(log["coordinate"], "nodes:Query.nodes[0]");
        assert_eq!(log["count"], 2);
    }
    for mock in [nodes, film] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn type_level_entity_true_binds_the_representation_to_this() {
    let mut server = mockito::Server::new_async().await;
    let supergraph = tempfile::NamedTempFile::with_suffix(".graphql").unwrap();
    std::fs::write(
        supergraph.path(),
        include_str!("../../../bin/router/src/query_planner/tests/fixtures/connectors/library/supergraph.graphql")
            .replace(r#"selection: "id inStock: available""#, r#"entity: true, selection: "id inStock: available""#),
    ).unwrap();
    let router = TestRouter::builder()
        .inline_config(format!(
            "supergraph: {{ source: file, path: {} }}",
            supergraph.path().display()
        ))
        .with_subgraphs_url(server.url())
        .with_subgraph_origins(super::LIBRARY_ORIGINS)
        .build()
        .start()
        .await;
    let sample = server
        .mock("GET", "/circulation/sample")
        .with_body(r#"{"id":"sample","available":true}"#)
        .create_async()
        .await;
    let body = router
        .send_graphql_request("{ publicationSample { inStock } }", None, None)
        .await
        .string_body()
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"data":{"publicationSample":{"inStock":true}}})
    );
    sample.assert_async().await;
}

#[ntex::test]
async fn should_resolve_interface_objects_without_losing_concrete_types() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/library/supergraph.graphql
            error_masking:
              all:
                enabled: false
            "#,
        )
        .with_subgraphs_url(server.url())
        .with_subgraph_origins(super::LIBRARY_ORIGINS)
        .build()
        .start()
        .await;
    let catalog = server.mock("POST", "/graphql")
        .with_header("content-type", "application/json")
        .with_body(r#"{"data":{"shelf":[{"__typename":"Map","id":"map","scale":1000},{"__typename":"Journal","id":"journal","issue":23}]}}"#)
        .create_async().await;
    let map = server
        .mock("GET", "/circulation/map")
        .with_body(r#"{"id":"map","available":true}"#)
        .create_async()
        .await;
    let journal = server
        .mock("GET", "/circulation/journal")
        .with_body(r#"{"id":"journal","available":false}"#)
        .create_async()
        .await;
    let sample = server
        .mock("GET", "/circulation/sample")
        .with_body(r#"{"id":"sample","available":true}"#)
        .create_async()
        .await;
    let body = router.send_graphql_request("{ shelf { __typename available: inStock ... on Map { scale } ... on Journal { issue } } publicationSample { id inStock } }", None, None).await;
    insta::assert_snapshot!(body.json_body_string_pretty().await, @r#"
    {
      "data": {
        "shelf": [
          {
            "__typename": "Map",
            "available": true,
            "scale": 1000
          },
          {
            "__typename": "Journal",
            "available": false,
            "issue": 23
          }
        ],
        "publicationSample": {
          "id": "sample",
          "inStock": true
        }
      }
    }
    "#);
    for mock in [catalog, map, journal, sample] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn should_defer_entity_hops_on_the_same_root_list() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/catalog/supergraph.graphql
            error_masking:
              all:
                enabled: false
            defer:
              enabled: true
            "#,
        )
        .with_subgraphs_url(server.url())
        .with_subgraph_origins(super::CATALOG_ORIGINS)
        .build()
        .start()
        .await;
    let plants = server
        .mock("GET", "/store/plants")
        .match_query(mockito::Matcher::Any)
        .with_body(r#"{"items":[{"sku":"rose","label":"Rose"}]}"#)
        .create_async()
        .await;
    let visits = server
        .mock("GET", "/store/plants/rose/observations?region=eu")
        .with_body(r#"[{"id":"one"},{"id":"two"}]"#)
        .create_async()
        .await;
    let detail = server
        .mock("GET", "/store/observations?region=eu&id=one&id=two")
        .with_body(r#"[{"id":"two","reference":"ref-two","notes":"second"},{"id":"one","reference":"ref-one","notes":"first"}]"#)
        .create_async()
        .await;
    let deferred = send_deferred(
        &router,
        r#"{ plants { name ... @defer(label: "visits") { observations { key: reference notes } } } }"#,
        None,
    )
    .await;
    assert_eq!(
        deferred.parts[0]["data"],
        json!({"plants":[{"name":"Rose"}]})
    );
    assert_eq!(
        deferred.parts[0]["pending"][0]["path"],
        json!(["plants", 0])
    );
    assert_eq!(deferred.parts[0]["pending"][0]["label"], "visits");
    assert_eq!(deferred.parts.last().unwrap()["hasNext"], false);
    assert_eq!(
        deferred.merged,
        json!({"data":{"plants":[{"name":"Rose","observations":[{"key":"ref-one","notes":"first"},{"key":"ref-two","notes":"second"}]}]}})
    );
    for mock in [plants, visits, detail] {
        mock.assert_async().await;
    }
}
