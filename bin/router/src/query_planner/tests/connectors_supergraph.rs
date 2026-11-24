#[cfg(test)]
mod connectors_supergraph_tests {
    use crate::query_planner::connector_plan::{
        ConnectQueryParams, ConnectorBatchSettings, ConnectorFetchKey, ConnectorIsSuccess,
        ConnectorPlanBook, ENTITY_CONNECTOR_FIELD,
    };
    use crate::query_planner::graph::edge::PlannerOverrideContext;
    use crate::query_planner::planner::plan_nodes::{FetchNode, PlanNode};
    use crate::query_planner::state::supergraph_state::{SupergraphDefinition, SupergraphState};
    use crate::query_planner::utils::parsing::{parse_operation, parse_schema};

    use super::super::testkit::build_query_plan_with_connector_book;

    #[test]
    fn parses_join_directive_connect_args() {
        let sdl = include_str!("../../../fixture/tests/connectors-post.supergraph.graphql");
        let doc = parse_schema(sdl);
        let state = SupergraphState::new(&doc);
        assert!(
            state
                .schema_join_directives
                .iter()
                .any(|d| d.name == "source"),
            "expected @join__directive source on schema"
        );
        let query = state.definitions.get("Query").expect("Query type");
        let q = match query {
            SupergraphDefinition::Object(o) => o,
            _ => panic!("expected object"),
        };
        let post = q.fields.get("post").expect("post field");
        let connect = post
            .join_directives
            .iter()
            .find(|d| d.name == "connect")
            .expect("connect directive");
        let args = connect.args.as_ref().expect("args");
        assert_eq!(
            args.get("selection").and_then(|v| v.as_str()),
            Some("id title")
        );
        let http = args.get("http").and_then(|v| v.as_object()).expect("http");
        assert!(http.get("GET").and_then(|v| v.as_str()).is_some());
    }

    #[test]
    fn parses_connect_post_body_and_mutation_field() {
        let sdl = include_str!("../../../fixture/tests/connectors-create-post.supergraph.graphql");
        let doc = parse_schema(sdl);
        let state = SupergraphState::new(&doc);
        assert_eq!(state.mutation_type.as_deref(), Some("Mutation"));
        let mutation = state.definitions.get("Mutation").expect("Mutation type");
        let m = match mutation {
            SupergraphDefinition::Object(o) => o,
            _ => panic!("expected object"),
        };
        let create = m.fields.get("createPost").expect("createPost field");
        let connect = create
            .join_directives
            .iter()
            .find(|d| d.name == "connect")
            .expect("connect directive");
        let args = connect.args.as_ref().expect("args");
        let http = args.get("http").and_then(|v| v.as_object()).expect("http");
        assert_eq!(http.get("POST").and_then(|v| v.as_str()), Some("/posts"));
        let body = http
            .get("body")
            .and_then(|v| v.as_str())
            .expect("body string");
        assert!(body.contains("{$args.title}"));
        assert!(body.contains("{$args.body}"));
    }

    #[test]
    fn ecommerce_supergraph_type_level_connect_on_product_and_price() {
        let sdl = include_str!("../../../fixture/tests/ecommerce-listings-products.supergraph.graphql");
        let doc = parse_schema(sdl);
        let state = SupergraphState::new(&doc);
        let product = state.definitions.get("Product").expect("Product");
        let p = match product {
            SupergraphDefinition::Object(o) => o,
            _ => panic!("expected object"),
        };
        assert!(
            p.type_join_directives.iter().any(|d| d.name == "connect"),
            "Product should carry type-level @join__directive(connect)"
        );
        let price = state.definitions.get("Price").expect("Price");
        let pr = match price {
            SupergraphDefinition::Object(o) => o,
            _ => panic!("expected object"),
        };
        assert!(pr.type_join_directives.iter().any(|d| d.name == "connect"));
    }

    #[test]
    fn ecommerce_connector_plan_book_keys() {
        let sdl = include_str!("../../../fixture/tests/ecommerce-listings-products.supergraph.graphql");
        let doc = parse_schema(sdl);
        let state = SupergraphState::new(&doc);
        let book = ConnectorPlanBook::from_supergraph(&state).expect("connector book");
        assert!(
            book.get(&ConnectorFetchKey {
                subgraph: "products".into(),
                parent_type: "Query".into(),
                field: "products".into(),
            })
            .is_some(),
            "Query.products @connect"
        );
        for ty in ["Product", "Price"] {
            assert!(
                book.get(&ConnectorFetchKey {
                    subgraph: "products".into(),
                    parent_type: ty.into(),
                    field: ENTITY_CONNECTOR_FIELD.into(),
                })
                .is_some(),
                "{ty} $__entity from `$this` path"
            );
        }
    }

    fn push_fetch_label(f: &FetchNode, out: &mut Vec<String>) {
        if let Some(l) = &f.connector_label {
            out.push(l.clone());
        }
    }

    fn collect_connector_labels(node: &PlanNode, out: &mut Vec<String>) {
        match node {
            PlanNode::Fetch(f) => push_fetch_label(f, out),
            PlanNode::Flatten(n) => collect_connector_labels(&n.node, out),
            PlanNode::Sequence(s) => {
                for child in &s.nodes {
                    collect_connector_labels(child, out);
                }
            }
            PlanNode::Parallel(p) => {
                for child in &p.nodes {
                    collect_connector_labels(child, out);
                }
            }
            PlanNode::Condition(c) => {
                if let Some(n) = &c.if_clause {
                    collect_connector_labels(n, out);
                }
                if let Some(n) = &c.else_clause {
                    collect_connector_labels(n, out);
                }
            }
            PlanNode::Subscription(s) => push_fetch_label(&s.primary, out),
            PlanNode::Defer(d) => {
                if let Some(n) = d.primary.node.as_deref() {
                    collect_connector_labels(n, out);
                }
                for def in &d.deferred {
                    if let Some(n) = def.node.as_deref() {
                        collect_connector_labels(n, out);
                    }
                }
            }
            PlanNode::BatchFetch(_) => {}
        }
    }

    #[test]
    fn ecommerce_products_query_plan_attaches_apollo_style_connector_labels() {
        let doc = parse_operation(
            r#"
            {
              products {
                name
                variants {
                  id
                  name
                }
              }
            }
            "#,
        );
        let plan = build_query_plan_with_connector_book(
            "fixture/tests/ecommerce-listings-products.supergraph.graphql",
            doc,
            PlannerOverrideContext::default(),
        )
        .expect("plan");
        let mut labels = Vec::new();
        if let Some(node) = &plan.node {
            collect_connector_labels(node, &mut labels);
        }
        assert!(
            labels.iter().any(|l| l.contains("products.ecomm http: GET /products")),
            "root `Query.products` connector label; got {labels:?}"
        );
        assert!(
            labels.iter().any(|l| l.contains("products.ecomm http: GET /products/{$this.id}")),
            "expected type-level `$this` connector on entity fetch after list root; got {labels:?}"
        );
    }

    #[test]
    fn connector_plan_book_query_params_spread_and_source_static() {
        let sdl = include_str!("../../../fixture/tests/connectors-query-params.supergraph.graphql");
        let doc = parse_schema(sdl);
        let state = SupergraphState::new(&doc);
        let book = ConnectorPlanBook::from_supergraph(&state).expect("book");
        let plan = book
            .get(&ConnectorFetchKey {
                subgraph: "products".into(),
                parent_type: "Query".into(),
                field: "searchPosts".into(),
            })
            .expect("searchPosts");
        assert_eq!(plan.connect_query_params, ConnectQueryParams::SpreadFieldArgs);
        let (_, tenant_tmpl) = plan
            .source_query_param_templates
            .iter()
            .find(|(k, _)| k == "tenant")
            .expect("tenant from source");
        let empty = sonic_rs::json!({});
        assert_eq!(
            tenant_tmpl.render(&empty, None).expect("render tenant"),
            "acme"
        );
    }

    #[test]
    fn connector_plan_book_is_success_status_list() {
        let sdl = include_str!("../../../fixture/tests/connectors-is-success-404.supergraph.graphql");
        let doc = parse_schema(sdl);
        let state = SupergraphState::new(&doc);
        let book = ConnectorPlanBook::from_supergraph(&state).expect("book");
        let plan = book
            .get(&ConnectorFetchKey {
                subgraph: "products".into(),
                parent_type: "Query".into(),
                field: "probe404".into(),
            })
            .expect("probe404");
        assert_eq!(
            plan.is_success,
            ConnectorIsSuccess::StatusCodes(vec![200, 404])
        );
    }

    #[test]
    fn connector_plan_book_http_path_segments() {
        let sdl = include_str!("../../../fixture/tests/connectors-http-path-segments.supergraph.graphql");
        let doc = parse_schema(sdl);
        let state = SupergraphState::new(&doc);
        let book = ConnectorPlanBook::from_supergraph(&state).expect("book");
        let plan = book
            .get(&ConnectorFetchKey {
                subgraph: "products".into(),
                parent_type: "Query".into(),
                field: "widgetPost".into(),
            })
            .expect("widgetPost");
        assert_eq!(plan.source_path_segments.len(), 2);
        assert_eq!(plan.connect_path_segments.len(), 1);
    }

    #[test]
    fn connector_plan_book_connect_on_interface_type_field() {
        let sdl = include_str!("../../../fixture/tests/connectors-interface-connect.supergraph.graphql");
        let doc = parse_schema(sdl);
        let state = SupergraphState::new(&doc);
        let book = ConnectorPlanBook::from_supergraph(&state).expect("book");
        assert!(
            book.get(&ConnectorFetchKey {
                subgraph: "products".into(),
                parent_type: "Searchable".into(),
                field: "term".into(),
            })
            .is_some(),
            "interface field connect metadata in ConnectorPlanBook"
        );
    }

    #[test]
    fn connector_plan_book_entity_batch_max_size() {
        let sdl = include_str!("../../../fixture/tests/connectors-entity-batch.supergraph.graphql");
        let doc = parse_schema(sdl);
        let state = SupergraphState::new(&doc);
        let book = ConnectorPlanBook::from_supergraph(&state).expect("book");
        let plan = book
            .get(&ConnectorFetchKey {
                subgraph: "products".into(),
                parent_type: "Product".into(),
                field: ENTITY_CONNECTOR_FIELD.into(),
            })
            .expect("Product $__entity connector");
        assert_eq!(
            plan.connector_batch,
            Some(ConnectorBatchSettings { max_size: 16 })
        );
        assert!(plan.uses_batch_variable());
    }

    #[test]
    fn connector_plan_book_source_http_headers_on_transport() {
        let sdl = include_str!("../../../fixture/tests/connectors-query-params.supergraph.graphql");
        let doc = parse_schema(sdl);
        let state = SupergraphState::new(&doc);
        let book = ConnectorPlanBook::from_supergraph(&state).expect("book");
        let plan = book
            .get(&ConnectorFetchKey {
                subgraph: "products".into(),
                parent_type: "Query".into(),
                field: "searchPosts".into(),
            })
            .expect("searchPosts");
        assert!(
            plan
                .source_headers
                .iter()
                .any(|(n, _)| n == "X-Api-From"),
            "expected @source http.headers on transport"
        );
        assert!(
            plan.headers.iter().any(|(n, _)| n == "X-Api-From"),
            "expected @connect http.headers on transport"
        );
        assert!(
            plan.source_headers_propagate
                .iter()
                .any(|(out, from)| out == "X-Forwarded-Tenant" && from == "X-Tenant"),
            "expected @source http.headers `from` propagation entry"
        );
        assert!(
            plan.source_headers_propagate
                .iter()
                .any(|(out, from)| out == "X-Trace-Id" && from == "X-Trace-Id"),
            "expected @source http.headers shorthand to imply same-name forward"
        );
        assert!(
            plan.headers_propagate
                .iter()
                .any(|(out, from)| out == "Authorization" && from == "X-User-Auth"),
            "expected @connect http.headers `from` propagation entry"
        );
    }
}
