//! Plugin hooks with deferred operations: the `on_execute` end hook runs once, before the
//! primary part, and the deferred fetches go through the subgraph hook too.

use std::sync::atomic::{AtomicUsize, Ordering};

use hive_router::plugins::hooks::on_execute::{
    OnExecuteEndHookPayload, OnExecuteStartHookPayload, OnExecuteStartHookResult,
};
use hive_router::plugins::hooks::on_graphql_error::{
    OnGraphQLErrorHookPayload, OnGraphQLErrorHookResult,
};
use hive_router::plugins::hooks::on_plugin_init::{OnPluginInitPayload, OnPluginInitResult};
use hive_router::plugins::hooks::on_subgraph_execute::{
    OnSubgraphExecuteStartHookPayload, OnSubgraphExecuteStartHookResult,
};
use hive_router::plugins::plugin_trait::{EndHookPayload, RouterPlugin, StartHookPayload};

use super::Setup;
use crate::testkit::{ClientResponseExt, TestRouter, TestSubgraphs};

#[derive(Default)]
struct DeferHooksPlugin;

static SUBGRAPH_CALLS: AtomicUsize = AtomicUsize::new(0);

#[hive_router::async_trait]
impl RouterPlugin for DeferHooksPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "test_defer_hooks"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    async fn on_execute<'exec>(
        &'exec self,
        payload: OnExecuteStartHookPayload<'exec>,
    ) -> OnExecuteStartHookResult<'exec> {
        payload.on_end(|mut end_payload: OnExecuteEndHookPayload<'exec>| {
            let has_next = end_payload.has_next;
            end_payload.add_extension("has_next", has_next);
            if let Some(cost) = &end_payload.demand_control_cost {
                let estimated = cost.estimated;
                end_payload.add_extension("estimated", estimated);
                let removed = end_payload
                    .remove_response_header(&http::HeaderName::from_static("x-cost-actual"))
                    .is_some();
                end_payload.add_extension("removed", removed);
            }
            end_payload.proceed()
        })
    }

    async fn on_subgraph_execute<'exec>(
        &'exec self,
        payload: OnSubgraphExecuteStartHookPayload<'exec>,
    ) -> OnSubgraphExecuteStartHookResult<'exec> {
        SUBGRAPH_CALLS.fetch_add(1, Ordering::Relaxed);
        payload.proceed()
    }
}

#[ntex::test]
async fn hooks_run_for_deferred_operations() {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            defer:
                enabled: true
            plugins:
                test_defer_hooks:
                    enabled: true
            "#,
        )
        .register_plugin::<DeferHooksPlugin>()
        .build()
        .start()
        .await;
    let setup = Setup { subgraphs, router };
    let (_, body) = setup
        .send_raw(
            "{ topProducts(first: 1) { upc ... @defer { reviews { body } } } }",
            None,
            "multipart/mixed",
        )
        .await;
    // the end hook ran once, before the primary part
    assert!(body.contains(r#""extensions":{"has_next":true}"#), "{body}");
    // the deferred `reviews` fetch went through the subgraph hook too
    assert_eq!(SUBGRAPH_CALLS.load(Ordering::Relaxed), 2, "{body}");
}

/// With demand control on, the end hook of a deferred operation gets the cost too
#[ntex::test]
async fn end_hook_gets_the_cost_with_defer() {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            defer:
                enabled: true
            demand_control:
                enabled: true
                operation_cost:
                  max: 1000
                  mode: measure
                  expose_headers:
                    actual: true
                subgraphs_budget:
                  mode: measure
            plugins:
                test_defer_hooks:
                    enabled: true
            "#,
        )
        .register_plugin::<DeferHooksPlugin>()
        .build()
        .start()
        .await;
    let setup = Setup { subgraphs, router };
    let response = setup
        .router
        .serv()
        .post(setup.router.graphql_path())
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::ACCEPT, "multipart/mixed")
        .send_json(&serde_json::json!({
            "query": "{ topProducts(first: 1) { upc ... @defer { reviews { body } } } }"
        }))
        .await
        .unwrap();
    let exposed = response.headers().contains_key("x-cost-actual");
    let body = response.string_body().await;
    assert!(body.contains(r#""estimated":"#), "{body}");
    assert!(body.contains(r#""removed":true"#), "{body}");
    assert!(!exposed);
}

/// Answers any GraphQL error with a 500
#[derive(Default)]
struct ErrorStatusPlugin;

#[hive_router::async_trait]
impl RouterPlugin for ErrorStatusPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "test_error_status"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    fn on_graphql_error<'req>(
        &self,
        mut payload: OnGraphQLErrorHookPayload<'req>,
    ) -> OnGraphQLErrorHookResult<'req> {
        payload.status_code = http::StatusCode::INTERNAL_SERVER_ERROR;
        payload.proceed()
    }
}

/// `inventory` fails, and the plugin turns any error into a 500
async fn failing_inventory_with_error_status() -> Setup {
    let subgraphs = TestSubgraphs::builder()
        .with_on_request(|req| {
            req.path.contains("inventory").then(|| {
                crate::testkit::ResponseLike::new(
                    http::StatusCode::INTERNAL_SERVER_ERROR,
                    Some(r#"{"errors":[{"message":"inventory is down"}]}"#.to_string()),
                    crate::some_header_map! { http::header::CONTENT_TYPE => "application/json" },
                )
            })
        })
        .build()
        .start()
        .await;
    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            defer:
                enabled: true
            plugins:
                test_error_status:
                    enabled: true
            "#,
        )
        .register_plugin::<ErrorStatusPlugin>()
        .build()
        .start()
        .await;
    Setup { subgraphs, router }
}

/// A multipart response keeps the status a regular one gets: a regular response to a client
/// that only takes `multipart/mixed`, and a deferred one with errors in its primary part.
#[ntex::test]
async fn multipart_responses_keep_the_status() {
    let setup = failing_inventory_with_error_status().await;
    let accept = Some("multipart/mixed");

    // nothing deferred, sent as the only part
    let plain = setup
        .raw("{ topProducts(first: 1) { upc inStock } }", None, accept)
        .await;
    assert!(plain.starts_with("500 "), "{plain}");
    assert!(plain.contains("inventory"), "{plain}");

    // the error is in the primary part, the head goes out with it
    let primary = setup
        .raw(
            "{ topProducts(first: 1) { upc inStock ... @defer { name } } }",
            None,
            accept,
        )
        .await;
    assert!(primary.starts_with("500 "), "{primary}");
    assert!(primary.contains(r#""hasNext":true"#), "{primary}");

    // the error is only in a deferred part, the head is out by then
    let deferred = setup
        .raw(
            "{ topProducts(first: 1) { upc ... @defer { inStock } } }",
            None,
            accept,
        )
        .await;
    assert!(deferred.starts_with("200 "), "{deferred}");
    assert!(deferred.contains("inventory"), "{deferred}");
}

/// An error on a deferred field can come in before the primary part is out, when the deferred
/// fetch is the faster one. It still goes out with its part, and doesn't decide the primary
/// part's status.
#[ntex::test]
async fn an_early_deferred_error_leaves_the_status() {
    let subgraphs = TestSubgraphs::builder()
        .with_on_request(|req| {
            req.path.contains("accounts").then(|| {
                crate::testkit::ResponseLike::new(
                    http::StatusCode::OK,
                    Some(
                        r#"{"data":{"me":null},"errors":[{"message":"no user","path":["me"]}]}"#
                            .to_string(),
                    ),
                    crate::some_header_map! { http::header::CONTENT_TYPE => "application/json" },
                )
            })
        })
        // the primary part waits for `products`, the deferred `me` is in long before
        .with_path_delay("/products", std::time::Duration::from_millis(500))
        .build()
        .start()
        .await;
    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            defer:
                enabled: true
            plugins:
                test_error_status:
                    enabled: true
            "#,
        )
        .register_plugin::<ErrorStatusPlugin>()
        .build()
        .start()
        .await;
    let setup = Setup { subgraphs, router };
    let response = setup
        .raw(
            "{ topProducts(first: 1) { upc } ... @defer { me { id } } }",
            None,
            Some("multipart/mixed"),
        )
        .await;
    assert!(response.starts_with("200 "), "{response}");
    // the error went out with the deferred part, not the primary one
    let primary = response
        .lines()
        .find(|line| line.contains(r#""hasNext":true"#))
        .unwrap_or_default();
    assert!(!primary.contains(r#""service":"accounts""#), "{response}");
    assert!(response.contains(r#""service":"accounts""#), "{response}");
}

/// Replaces whatever errors the end hook gets with its own one, and says how many it got.
#[derive(Default)]
struct ReplaceErrorsPlugin;

#[hive_router::async_trait]
impl RouterPlugin for ReplaceErrorsPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "test_replace_errors"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    async fn on_execute<'exec>(
        &'exec self,
        payload: OnExecuteStartHookPayload<'exec>,
    ) -> OnExecuteStartHookResult<'exec> {
        payload.on_end(|mut end_payload: OnExecuteEndHookPayload<'exec>| {
            let seen = end_payload.errors.len();
            end_payload.add_extension("errors_seen", seen);
            end_payload.errors.clear();
            end_payload.with_error(hive_router::GraphQLError::from_message_and_code(
                "hook error",
                "HOOK_ERROR",
            ));
            end_payload.proceed()
        })
    }
}

/// `products` is down and answers before the slow primary `accounts` call. Its error is the
/// deferred part's, so the end hook, which runs for the primary part, never sees it, and the
/// error the hook puts in its place stays in the primary part.
#[ntex::test]
async fn end_hooks_only_get_the_primary_part_errors() {
    let subgraphs = TestSubgraphs::builder()
        .with_on_request(|req| {
            (req.path == "/products").then(|| {
                crate::testkit::ResponseLike::new(
                    http::StatusCode::INTERNAL_SERVER_ERROR,
                    Some("boom".to_string()),
                    None,
                )
            })
        })
        .with_path_delay("/accounts", std::time::Duration::from_millis(500))
        .build()
        .start()
        .await;
    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            defer:
                enabled: true
            plugins:
                test_replace_errors:
                    enabled: true
            "#,
        )
        .register_plugin::<ReplaceErrorsPlugin>()
        .build()
        .start()
        .await;
    let setup = Setup { subgraphs, router };
    let (_, body) = setup
        .send_raw(
            "{ me { id } ... @defer { topProducts(first: 1) { upc } } }",
            None,
            "multipart/mixed",
        )
        .await;
    let parts = super::multipart_parts(&body);
    assert_eq!(parts.len(), 2, "{body}");
    assert_eq!(parts[0]["extensions"]["errors_seen"], 0, "{body}");
    assert_eq!(parts[0]["errors"][0]["message"], "hook error", "{body}");
    assert_eq!(
        parts[1]["incremental"][0]["errors"][0]["extensions"]["service"], "products",
        "{body}"
    );
}

/// Answers every operation with a plain 403 from `on_execute`.
#[derive(Default)]
struct ForbidPlugin;

#[hive_router::async_trait]
impl RouterPlugin for ForbidPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "test_forbid"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    async fn on_execute<'exec>(
        &'exec self,
        payload: OnExecuteStartHookPayload<'exec>,
    ) -> OnExecuteStartHookResult<'exec> {
        payload.end_with_response(hive_router::plugins::plugin_trait::EarlyHTTPResponse {
            body: br#"{"message":"forbidden"}"#.to_vec(),
            headers: http::HeaderMap::new(),
            status_code: http::StatusCode::FORBIDDEN,
        })
    }
}

/// A plugin's own response to a deferred operation goes out as it is, like it would without
/// `@defer`, not as a part of an incremental response.
#[ntex::test]
async fn a_plugin_response_is_not_a_part() {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            defer:
                enabled: true
            plugins:
                test_forbid:
                    enabled: true
            "#,
        )
        .register_plugin::<ForbidPlugin>()
        .build()
        .start()
        .await;
    let setup = Setup { subgraphs, router };
    let response = setup
        .raw(
            "{ topProducts(first: 1) { upc ... @defer { name } } }",
            None,
            Some("multipart/mixed;incrementalSpec=v0.2, application/json"),
        )
        .await;
    assert_eq!(
        response,
        "403 Forbidden\napplication/json\n{\"message\":\"forbidden\"}"
    );
}

/// Reads and changes the primary part's data in the end hook: the first product goes null (its
/// deferred part with it), the second one's `name` changes, and it says which objects it saw.
#[derive(Default)]
struct EditPrimaryPlugin;

#[hive_router::async_trait]
impl RouterPlugin for EditPrimaryPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "test_edit_primary"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    async fn on_execute<'exec>(
        &'exec self,
        payload: OnExecuteStartHookPayload<'exec>,
    ) -> OnExecuteStartHookResult<'exec> {
        payload.on_end(|mut end_payload: OnExecuteEndHookPayload<'exec>| {
            let mut seen = Vec::new();
            end_payload.data.walk_objects(|object| {
                seen.push(object.type_name().to_string());
            });
            let mut root = end_payload.data.root_mut().unwrap();
            let mut top = root.field_mut("topProducts").unwrap();
            let mut list = top.as_list_mut().unwrap();
            list.item_mut(0)
                .unwrap()
                .set_null_with_error("first product hidden");
            let mut second = list.item_mut(1).unwrap();
            let mut product = second.as_object_mut().unwrap();
            product.field_mut("name").unwrap().set("renamed").unwrap();
            end_payload.add_extension("seen", seen);
            end_payload.proceed()
        })
    }
}

/// Fills in the `email` the subgraph sent as null
#[derive(Default)]
struct FillEmailPlugin;

#[hive_router::async_trait]
impl RouterPlugin for FillEmailPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "test_fill_email"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    async fn on_execute<'exec>(
        &'exec self,
        payload: OnExecuteStartHookPayload<'exec>,
    ) -> OnExecuteStartHookResult<'exec> {
        payload.on_end(|mut end_payload: OnExecuteEndHookPayload<'exec>| {
            let mut root = end_payload.data.root_mut().unwrap();
            let mut me = root.field_mut("me").unwrap();
            let mut user = me.as_object_mut().unwrap();
            user.field_mut("email").unwrap().set("Anonymous").unwrap();
            end_payload.proceed()
        })
    }
}

/// A plugin fills in a non-null field the subgraph sent as null: the deferred part still
/// goes out, the null isn't there anymore.
#[ntex::test]
async fn end_hook_repairs_a_null_the_deferred_part_would_fail_on() {
    let subgraphs = TestSubgraphs::builder()
        .with_on_request(|req| {
            let entities_call = req
                .body
                .as_ref()
                .is_some_and(|body| String::from_utf8_lossy(body).contains("_entities"));
            if entities_call {
                return super::respond(
                    serde_json::json!({ "data": { "_entities": [{ "name": "Hello" }] } }),
                );
            }
            super::respond(serde_json::json!({
                "data": { "me": { "__typename": "User", "id": "1", "email": null } }
            }))
        })
        .build()
        .start()
        .await;
    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(
            r#"
            supergraph:
                source: file
                path: src/defer/supergraph.graphql
            defer:
                enabled: true
            plugins:
                test_fill_email:
                    enabled: true
            "#,
        )
        .register_plugin::<FillEmailPlugin>()
        .build()
        .start()
        .await;
    let setup = Setup { subgraphs, router };
    let (_, body) = setup
        .send_raw(
            r#"{ me { email ... @defer(label: "later") { name } } }"#,
            None,
            "multipart/mixed",
        )
        .await;
    let parts = super::multipart_parts(&body);
    assert_eq!(parts.len(), 2, "{body}");
    assert_eq!(parts[0]["data"]["me"]["email"], "Anonymous", "{body}");
    assert_eq!(
        parts[1]["incremental"][0]["data"],
        serde_json::json!({ "name": "Hello" }),
        "{body}"
    );
    assert_eq!(
        parts[1]["completed"],
        serde_json::json!([{ "id": "0" }]),
        "{body}"
    );
}

/// The end hook reads the run like on a request without `@defer`, and its changes go out: in
/// the primary part, and in what comes after (no part for the product it nulled)
#[ntex::test]
async fn end_hooks_change_the_primary_part() {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            defer:
                enabled: true
            plugins:
                test_edit_primary:
                    enabled: true
            "#,
        )
        .register_plugin::<EditPrimaryPlugin>()
        .build()
        .start()
        .await;
    let setup = Setup { subgraphs, router };
    let (_, body) = setup
        .send_raw(
            "{ topProducts(first: 2) { upc name ... @defer { reviews { body } } } }",
            None,
            "multipart/mixed",
        )
        .await;
    let parts = super::multipart_parts(&body);
    assert_eq!(parts.len(), 2, "{body}");
    let primary = &parts[0];
    // the deferred `reviews` aren't there yet, plugins see the primary part
    assert_eq!(
        primary["extensions"]["seen"],
        serde_json::json!(["Query", "Product", "Product"]),
        "{body}"
    );
    assert_eq!(
        primary["data"]["topProducts"][0],
        serde_json::Value::Null,
        "{body}"
    );
    assert_eq!(
        primary["data"]["topProducts"][1]["name"], "renamed",
        "{body}"
    );
    assert_eq!(
        primary["errors"][0]["message"], "first product hidden",
        "{body}"
    );
    assert_eq!(
        primary["errors"][0]["path"],
        serde_json::json!(["topProducts", 0]),
        "{body}"
    );
    // one part pending, for the product still there
    assert_eq!(
        primary["pending"],
        serde_json::json!([{ "id": "0", "path": ["topProducts", 1] }]),
        "{body}"
    );
    let later = &parts[1];
    assert_eq!(later["incremental"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(later["incremental"][0]["id"], "0", "{body}");
    assert!(
        later["incremental"][0]["data"]["reviews"].is_array(),
        "{body}"
    );
    assert_eq!(
        later["completed"],
        serde_json::json!([{ "id": "0" }]),
        "{body}"
    );
    assert_eq!(later["hasNext"], false, "{body}");
}

/// With plugins, the run leaves masking to after their hooks. A timeout ends the response
/// without them, and the error the deferred part already has is masked all the same.
#[ntex::test]
async fn timeout_masks_the_errors_of_the_deferred_parts_with_plugins() {
    let subgraphs = TestSubgraphs::builder()
        .with_on_request(|req| {
            (req.path == "/reviews").then(|| {
                crate::testkit::ResponseLike::new(
                    http::StatusCode::OK,
                    Some(
                        r#"{"data":{"_entities":[{"reviews":null}]},"errors":[{"message":"secret","path":["_entities",0,"reviews"]}]}"#
                            .to_string(),
                    ),
                    crate::some_header_map! { http::header::CONTENT_TYPE => "application/json" },
                )
            })
        })
        .with_path_delay("/inventory", std::time::Duration::from_millis(3000))
        .build()
        .start()
        .await;
    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            defer:
                enabled: true
            traffic_shaping:
                router:
                    request_timeout: 1s
            plugins:
                test_error_status:
                    enabled: true
            "#,
        )
        .register_plugin::<ErrorStatusPlugin>()
        .build()
        .start()
        .await;
    let setup = Setup { subgraphs, router };
    let raw = setup
        .raw(
            "{ topProducts(first: 1) { upc ... @defer { inStock reviews { body } } } }",
            None,
            Some("multipart/mixed"),
        )
        .await;
    assert!(raw.contains("GATEWAY_TIMEOUT"), "{raw}");
    assert!(raw.contains("Unexpected error"), "{raw}");
    assert!(!raw.contains("secret"), "{raw}");
}

/// Tags each error with the status its hook got, then sets 418
#[derive(Default)]
struct SeenStatusPlugin;

#[hive_router::async_trait]
impl RouterPlugin for SeenStatusPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "test_seen_status"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    fn on_graphql_error<'req>(
        &self,
        mut payload: OnGraphQLErrorHookPayload<'req>,
    ) -> OnGraphQLErrorHookResult<'req> {
        let seen = payload.status_code.as_u16();
        (payload.error.extensions.extensions).insert("seen".into(), sonic_rs::json!(seen));
        payload.status_code = http::StatusCode::IM_A_TEAPOT;
        payload.proceed()
    }
}

/// A timeout runs `on_graphql_error` once for the whole batch: the parts' errors first, the
/// timeout error last, the status one hook sets carried to the next
#[ntex::test]
async fn timeout_runs_the_error_hooks_in_one_batch() {
    let subgraphs = TestSubgraphs::builder()
        .with_on_request(|req| {
            (req.path == "/reviews").then(|| {
                crate::testkit::ResponseLike::new(
                    http::StatusCode::OK,
                    Some(
                        r#"{"data":{"_entities":[{"reviews":null}]},"errors":[{"message":"failed","path":["_entities",0,"reviews"]}]}"#
                            .to_string(),
                    ),
                    crate::some_header_map! { http::header::CONTENT_TYPE => "application/json" },
                )
            })
        })
        .with_path_delay("/inventory", std::time::Duration::from_millis(3000))
        .build()
        .start()
        .await;
    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            defer:
                enabled: true
            traffic_shaping:
                router:
                    request_timeout: 1s
            plugins:
                test_seen_status:
                    enabled: true
            "#,
        )
        .register_plugin::<SeenStatusPlugin>()
        .build()
        .start()
        .await;
    let setup = Setup { subgraphs, router };
    let raw = setup
        .raw(
            "{ topProducts(first: 1) { upc ... @defer { inStock reviews { body } } } }",
            None,
            Some("multipart/mixed"),
        )
        .await;
    let parts = super::multipart_parts(&raw);
    let last = parts.last().expect("parts");
    let errors = &last["completed"][0]["errors"];
    let seen: Vec<_> = (errors.as_array().expect("errors").iter())
        .map(|e| {
            (
                e["extensions"]["code"].clone(),
                e["extensions"]["seen"].clone(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        vec![
            ("DOWNSTREAM_SERVICE_ERROR".into(), 200.into()),
            ("GATEWAY_TIMEOUT".into(), 418.into()),
        ],
        "{raw}"
    );
}

// puts a fake `queryPlan` in at the start, clears everything at the end
#[derive(Default)]
struct ClearExtensionsPlugin;

#[hive_router::async_trait]
impl RouterPlugin for ClearExtensionsPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "test_clear_extensions"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    async fn on_execute<'exec>(
        &'exec self,
        mut payload: OnExecuteStartHookPayload<'exec>,
    ) -> OnExecuteStartHookResult<'exec> {
        payload.add_extension("queryPlan", "fake");
        payload.on_end(|mut end_payload: OnExecuteEndHookPayload<'exec>| {
            end_payload.extensions.clear();
            end_payload.add_extension("cleared", true);
            end_payload.proceed()
        })
    }
}

/// The exposed plan goes out whatever the hooks do with the extensions, with and without
/// `@defer`
#[ntex::test]
async fn exposed_plan_survives_the_end_hooks() {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(
            r#"
            supergraph:
                source: file
                path: supergraph.graphql
            defer:
                enabled: true
            query_planner:
                allow_expose: true
            plugins:
                test_clear_extensions:
                    enabled: true
            "#,
        )
        .register_plugin::<ClearExtensionsPlugin>()
        .build()
        .start()
        .await;
    let expose = hive_router::pipeline::execution::EXPOSE_QUERY_PLAN_HEADER.as_str();
    for query in [
        "{ topProducts(first: 1) { upc } }",
        "{ topProducts(first: 1) { upc ... @defer { reviews { body } } } }",
    ] {
        let response = router
            .serv()
            .post(router.graphql_path())
            .header(http::header::CONTENT_TYPE, "application/json")
            .header(http::header::ACCEPT, "multipart/mixed")
            .header(expose, "true")
            .send_json(&serde_json::json!({ "query": query }))
            .await
            .unwrap();
        let body = response.string_body().await;
        assert!(body.contains(r#""queryPlan":{"#), "{body}");
        assert!(!body.contains("fake"), "{body}");
        assert!(body.contains(r#""cleared":true"#), "{body}");
    }
}
