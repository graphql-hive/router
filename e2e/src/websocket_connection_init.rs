#[cfg(test)]
mod websocket_connection_init_e2e_tests {
    use std::sync::Mutex;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use hive_router::{
        async_trait,
        http::StatusCode,
        ntex::ws,
        plugins::{
            hooks::{
                on_graphql_analysis::{OnGraphqlAnalysisHookPayload, OnGraphqlAnalysisHookResult},
                on_http_request::{OnHttpRequestHookFuture, OnHttpRequestHookPayload},
                on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
                on_subgraph_execute::{
                    OnSubgraphExecuteStartHookPayload, OnSubgraphExecuteStartHookResult,
                },
                on_websocket_connection_init::{
                    CloseCode, CloseFrame, OnWebSocketConnectionInitStartHookPayload,
                    OnWebSocketConnectionInitStartHookResult,
                },
            },
            plugin_trait::{EndHookPayload, RouterPlugin, StartHookPayload},
        },
        GraphQLError,
    };
    use jsonwebtoken::{encode, EncodingKey};
    use sonic_rs::{json, JsonContainerTrait, JsonValueTrait, Value};

    use crate::testkit::{websocket::RawWebSocketClient, Started, TestRouter, TestSubgraphs};

    /// What the test plugins did, tagged with the `id` of the connection's `connection_init`
    /// payload so tests only look at their own connections.
    static EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn record(event: String) {
        EVENTS.lock().expect("events lock").push(event);
    }

    fn recorded(event: &str) -> bool {
        EVENTS
            .lock()
            .expect("events lock")
            .iter()
            .any(|recorded| recorded == event)
    }

    /// Waits for a plugin to record `event`, they run on the router's side of the connection.
    async fn wait_for(event: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !recorded(event) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            let events = EVENTS.lock().expect("events lock").clone();
            panic!("{event:?} was not recorded, got {events:?}")
        });
    }

    fn connection_id(payload: &OnWebSocketConnectionInitStartHookPayload<'_>) -> String {
        payload
            .connection_init_payload
            .as_ref()
            .and_then(|init| init.fields.get("id"))
            .and_then(|id| id.as_str())
            .unwrap_or_default()
            .to_string()
    }

    /// Records `hook <id>` when its hook runs and `end <id> ...` with what its end callback
    /// gets when the connection closes.
    #[derive(Default)]
    struct EndRecorderPlugin;

    #[async_trait]
    impl RouterPlugin for EndRecorderPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_end_recorder"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_websocket_connection_init<'exec>(
            &'exec self,
            payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
        ) -> OnWebSocketConnectionInitStartHookResult<'exec> {
            let id = connection_id(&payload);
            record(format!("hook {id}"));
            payload.on_end(move |end| {
                let close = end
                    .close
                    .as_ref()
                    .map(|close| (close.code(), close.reason().to_string()));
                record(format!(
                    "end {id} acknowledged={} close={close:?}",
                    end.acknowledged
                ));
                end.proceed()
            })
        }
    }

    /// Puts a value in the plugin context on the upgrade request, for the hook to read.
    #[derive(Default)]
    struct UpgradeContextPlugin;

    struct FromUpgrade(&'static str);

    #[async_trait]
    impl RouterPlugin for UpgradeContextPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_upgrade_context"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        fn on_http_request<'req>(
            &'req self,
            payload: OnHttpRequestHookPayload<'req>,
        ) -> OnHttpRequestHookFuture<'req> {
            Box::pin(async move {
                payload.context.insert(FromUpgrade("set on the upgrade"));
                payload.proceed()
            })
        }

        async fn on_websocket_connection_init<'exec>(
            &'exec self,
            mut payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
        ) -> OnWebSocketConnectionInitStartHookResult<'exec> {
            let from_upgrade = payload
                .context
                .get_ref::<FromUpgrade>()
                .map(|value| value.0);
            payload.connection_ack_payload = json!({ "upgrade": from_upgrade }).into_object();
            payload.proceed()
        }
    }

    /// The user a connection authenticated as.
    struct ConnectionUser(&'static str);

    /// Authenticates connections from the `token` of their `connection_init` payload and
    /// removes it from the payload: `reader` is a user with the `read:price` scope,
    /// `shipping` has `read:shipping`, `anonymous` is let through unauthenticated,
    /// no token closes with `4401`, `custom` with
    /// `4499` and any other token with `4403`. Sends the user to subgraphs in
    /// `x-connection-user`.
    #[derive(Default)]
    struct TokenAuthPlugin;

    #[async_trait]
    impl RouterPlugin for TokenAuthPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_token_auth"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_websocket_connection_init<'exec>(
            &'exec self,
            mut payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
        ) -> OnWebSocketConnectionInitStartHookResult<'exec> {
            let token = payload
                .connection_init_payload
                .as_mut()
                .and_then(|init| init.fields.remove("token"));
            let (user, scope) = match token.as_ref().and_then(|token| token.as_str()) {
                Some("reader") => ("reader", "read:price"),
                Some("shipping") => ("shipping", "read:shipping"),
                Some("anonymous") => return payload.proceed(),
                Some("custom") => {
                    let close = CloseFrame::new(4499, "Custom close").expect("a sendable code");
                    return payload.end_with_response(CloseCode::Custom(close));
                }
                Some(_) => {
                    return payload.end_with_graphql_error(
                        GraphQLError::from_message_and_code("Forbidden token", "FORBIDDEN"),
                        StatusCode::FORBIDDEN,
                    )
                }
                None => {
                    return payload.end_with_graphql_error(
                        GraphQLError::from_message_and_code("Missing token", "UNAUTHENTICATED"),
                        StatusCode::UNAUTHORIZED,
                    )
                }
            };

            payload
                .request_context
                .write()
                .expect("request context lock")
                .authentication()
                .set_authenticated([scope]);
            payload.context.insert(ConnectionUser(user));
            if let Some(init) = payload.connection_init_payload.as_mut() {
                init.fields
                    .insert("x-authenticated-user".to_string(), json!(user));
            }
            payload.connection_ack_payload = json!({ "user": user }).into_object();
            payload.proceed()
        }

        async fn on_subgraph_execute<'exec>(
            &'exec self,
            mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
        ) -> OnSubgraphExecuteStartHookResult<'exec> {
            let user = payload
                .context
                .get_ref::<ConnectionUser>()
                .map(|user| http::HeaderValue::from_static(user.0));
            if let Some(user) = user {
                payload
                    .execution_request
                    .headers
                    .insert("x-connection-user", user);
            }
            payload.proceed()
        }
    }

    /// Records `dropped <id>` when it's dropped.
    struct DropRecorder(String);

    impl Drop for DropRecorder {
        fn drop(&mut self) {
            record(format!("dropped {}", self.0));
        }
    }

    /// A hook that waits for a `waitFor` event, `delayMs`, or forever if neither is set.
    /// Records `pending <id>` when it starts and `dropped <id>` when the router drops it.
    #[derive(Default)]
    struct PendingPlugin;

    #[async_trait]
    impl RouterPlugin for PendingPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_pending"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_websocket_connection_init<'exec>(
            &'exec self,
            payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
        ) -> OnWebSocketConnectionInitStartHookResult<'exec> {
            let id = connection_id(&payload);
            let _dropped = DropRecorder(id.clone());
            record(format!("pending {id}"));
            let fields = payload
                .connection_init_payload
                .as_ref()
                .map(|init| &init.fields);
            if let Some(event) = fields
                .and_then(|fields| fields.get("waitFor"))
                .and_then(|event| event.as_str())
            {
                wait_for(event).await;
            } else if let Some(delay) = fields
                .and_then(|fields| fields.get("delayMs"))
                .and_then(|delay| delay.as_u64())
            {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            } else {
                std::future::pending::<()>().await;
            }
            payload.proceed()
        }
    }

    #[derive(Default)]
    struct EmptyResponsePlugin;

    #[async_trait]
    impl RouterPlugin for EmptyResponsePlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_empty_response"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_graphql_analysis<'exec>(
            &'exec self,
            _payload: &mut OnGraphqlAnalysisHookPayload<'exec>,
        ) -> OnGraphqlAnalysisHookResult {
            OnGraphqlAnalysisHookResult::EndWithResponse(Default::default())
        }
    }

    #[derive(Default)]
    struct RejectPlugin;

    #[async_trait]
    impl RouterPlugin for RejectPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_reject"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_websocket_connection_init<'exec>(
            &'exec self,
            payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
        ) -> OnWebSocketConnectionInitStartHookResult<'exec> {
            record(format!("hook {}", connection_id(&payload)));
            payload.end_with_response(CloseCode::Forbidden("Forbidden".into()))
        }
    }

    /// A router with these plugins enabled, in this order: `test_end_recorder`,
    /// `test_upgrade_context`, `test_token_auth`, `test_pending`, `test_empty_response`, `test_reject`.
    async fn router(
        subgraphs: Option<&TestSubgraphs<Started>>,
        supergraph: &str,
        plugins: &[&str],
        extra_config: &str,
    ) -> TestRouter<Started> {
        let mut config = format!(
            "supergraph:\n    source: file\n    path: {supergraph}\nwebsocket:\n    enabled: true\n{extra_config}\n"
        );
        if !plugins.is_empty() {
            config.push_str("plugins:");
            for plugin in plugins {
                config.push_str(&format!("\n    {plugin}:\n        enabled: true"));
            }
        }
        let mut builder = TestRouter::builder().inline_config(config);
        if let Some(subgraphs) = subgraphs {
            builder = builder.with_subgraphs(subgraphs);
        }
        builder
            .register_plugin::<EndRecorderPlugin>()
            .register_plugin::<UpgradeContextPlugin>()
            .register_plugin::<TokenAuthPlugin>()
            .register_plugin::<PendingPlugin>()
            .register_plugin::<EmptyResponsePlugin>()
            .register_plugin::<RejectPlugin>()
            .build()
            .start()
            .await
    }

    async fn connect(router: &TestRouter<Started>) -> RawWebSocketClient {
        RawWebSocketClient::new(router.ws().await, Duration::from_secs(5))
    }

    /// The `payload` of the operation's first `next`.
    async fn first_result(client: &mut RawWebSocketClient, id: &str, query: &str) -> Value {
        client.subscribe(id, query).await;
        let text = client.next_text().await;
        let message: Value = sonic_rs::from_str(&text).expect("a json message");
        assert_eq!(message["type"].as_str(), Some("next"), "{text}");
        assert_eq!(message["id"].as_str(), Some(id), "{text}");
        message["payload"].clone()
    }

    /// The `payload` of the operation's only `next`, after which it completes.
    async fn result(client: &mut RawWebSocketClient, id: &str, query: &str) -> Value {
        let payload = first_result(client, id, query).await;
        let complete = client.next_text().await;
        assert!(complete.contains(r#""type":"complete""#), "{complete}");
        payload
    }

    /// The paths the errors of a result say were denied, sorted.
    fn denied(result: &Value) -> Vec<String> {
        let mut denied: Vec<String> = result["errors"]
            .as_array()
            .map(|errors| {
                errors
                    .iter()
                    .filter_map(|error| error["extensions"]["affectedPath"].as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        denied.sort();
        denied
    }

    #[ntex::test]
    async fn acknowledges_a_connection_the_hook_lets_through_with_its_ack_payload() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            Some(&subgraphs),
            "supergraph.graphql",
            &["test_token_auth"],
            "",
        )
        .await;

        let mut client = connect(&router).await;
        let ack = client.init_with(Some(r#"{"token":"reader"}"#)).await;
        assert_eq!(
            ack,
            r#"{"type":"connection_ack","payload":{"user":"reader"}}"#
        );

        let result = result(&mut client, "1", "{ topProducts { name } }").await;
        assert!(result["errors"].is_null(), "{result}");
        assert!(!result["data"].is_null(), "{result}");
    }

    #[ntex::test]
    async fn the_acknowledgement_is_unchanged_without_the_hook() {
        let without_plugins = router(None, "supergraph.graphql", &[], "").await;
        // a plugin that sets no ack payload
        let with_the_hook = router(None, "supergraph.graphql", &["test_end_recorder"], "").await;

        for router in [&without_plugins, &with_the_hook] {
            let mut client = connect(router).await;
            let ack = client
                .init_with(Some(r#"{"id":"bare-ack","token":"anything"}"#))
                .await;
            assert_eq!(ack, r#"{"type":"connection_ack"}"#);
        }
    }

    #[ntex::test]
    async fn a_plugin_closes_the_connection_with_its_code_without_acknowledging() {
        let router = router(None, "supergraph.graphql", &["test_token_auth"], "").await;

        for (payload, code, reason) in [
            ("{}", 4401, "Unauthorized"),
            (r#"{"token":"wrong"}"#, 4403, "Forbidden token"),
            (r#"{"token":"custom"}"#, 4499, "Custom close"),
        ] {
            let mut client = connect(&router).await;
            client.send_init(Some(payload)).await;
            let close = client.until_close().await;
            assert!(close.texts.is_empty(), "no ack for {payload}: {close:?}");
            assert_eq!(close.code, code, "{payload}");
            assert_eq!(close.reason.as_deref(), Some(reason), "{payload}");
        }
    }

    #[ntex::test]
    async fn end_callbacks_run_when_the_connection_closes() {
        let router = router(
            None,
            "supergraph.graphql",
            &["test_end_recorder", "test_token_auth"],
            "",
        )
        .await;

        // the client closes an acknowledged connection
        let mut client = connect(&router).await;
        client
            .init_with(Some(r#"{"id":"closed-by-client","token":"reader"}"#))
            .await;
        client
            .send(ws::Message::Close(Some(ws::CloseReason {
                code: ws::CloseCode::Normal,
                description: Some("bye".to_string()),
            })))
            .await;
        // the callbacks run once the connection is gone
        drop(client);
        wait_for(r#"end closed-by-client acknowledged=true close=Some((1000, "bye"))"#).await;

        // a later plugin refuses the connection, the earlier plugin's callback still runs
        let mut client = connect(&router).await;
        client
            .send_init(Some(r#"{"id":"refused","token":"wrong"}"#))
            .await;
        assert_eq!(client.until_close().await.code, 4403);
        drop(client);
        wait_for(r#"end refused acknowledged=false close=Some((4403, "Forbidden token"))"#).await;
    }

    #[ntex::test]
    async fn the_plugin_context_of_the_upgrade_request_reaches_the_hook() {
        let router = router(None, "supergraph.graphql", &["test_upgrade_context"], "").await;

        let mut client = connect(&router).await;
        let ack = client.init_with(None).await;
        assert_eq!(
            ack,
            r#"{"type":"connection_ack","payload":{"upgrade":"set on the upgrade"}}"#
        );
    }

    #[ntex::test]
    async fn the_hook_can_change_and_strip_the_connection_init_payload() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            Some(&subgraphs),
            "supergraph.graphql",
            &["test_token_auth"],
            r#"
headers:
    all:
        request:
            - propagate:
                named: x-context
            - propagate:
                named: token
            - propagate:
                named: x-authenticated-user
"#,
        )
        .await;

        let mut client = connect(&router).await;
        client
            .init_with(Some(r#"{"token":"reader","x-context":"sent-by-client"}"#))
            .await;
        result(&mut client, "1", "{ topProducts { name } }").await;

        let products_requests = subgraphs
            .get_requests_log("products")
            .expect("products was requested");
        let headers = &products_requests
            .last()
            .expect("a products request")
            .headers;
        assert_eq!(
            headers.get("x-context").expect("kept by the hook"),
            "sent-by-client"
        );
        assert_eq!(
            headers
                .get("x-authenticated-user")
                .expect("added by the hook"),
            "reader"
        );
        assert!(headers.get("token").is_none(), "removed by the hook");
    }

    #[ntex::test]
    async fn the_hook_state_reaches_every_operation_of_its_connection_only() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            Some(&subgraphs),
            "supergraph-authz.graphql",
            &["test_token_auth"],
            "",
        )
        .await;
        const QUERY: &str = "{ me { id } topProducts(first: 1) { upc price } }";

        // both connections are open at the same time, their operations interleaved
        let mut reader = connect(&router).await;
        reader.init_with(Some(r#"{"token":"reader"}"#)).await;
        let mut anonymous = connect(&router).await;
        anonymous.init_with(Some(r#"{"token":"anonymous"}"#)).await;

        for round in 0..2 {
            let id = round.to_string();
            let authenticated = result(&mut reader, &id, QUERY).await;
            assert!(denied(&authenticated).is_empty(), "{authenticated}");
            assert_eq!(
                authenticated["data"]["me"]["id"].as_str(),
                Some("1"),
                "{authenticated}"
            );

            let unauthenticated = result(&mut anonymous, &id, QUERY).await;
            assert_eq!(
                denied(&unauthenticated),
                ["me", "topProducts.price"],
                "{unauthenticated}"
            );
        }

        let accounts_requests = subgraphs
            .get_requests_log("accounts")
            .expect("accounts was requested");
        assert_eq!(
            accounts_requests.len(),
            2,
            "only the reader's me is fetched"
        );
        for request in &accounts_requests {
            assert_eq!(
                request
                    .headers
                    .get("x-connection-user")
                    .expect("the user from the hook"),
                "reader"
            );
        }
    }

    #[ntex::test]
    async fn subscription_events_are_authorized_with_the_hook_state() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            Some(&subgraphs),
            "supergraph-authz.graphql",
            &["test_token_auth"],
            "subscriptions:\n    enabled: true",
        )
        .await;
        const SUBSCRIPTION: &str =
            "subscription { reviewAdded(step: 1, intervalInMs: 0) { id body } }";

        let mut reader = connect(&router).await;
        reader.init_with(Some(r#"{"token":"reader"}"#)).await;
        let event = first_result(&mut reader, "1", SUBSCRIPTION).await;
        assert!(denied(&event).is_empty(), "{event}");
        assert!(
            event["data"]["reviewAdded"]["body"].is_str(),
            "the body of an @authenticated field: {event}"
        );

        let mut anonymous = connect(&router).await;
        anonymous.init_with(Some(r#"{"token":"anonymous"}"#)).await;
        let event = first_result(&mut anonymous, "1", SUBSCRIPTION).await;
        assert_eq!(denied(&event), ["reviewAdded.body"], "{event}");
    }

    const DEDUPE_CONFIG: &str = r#"
subscriptions:
    enabled: true
traffic_shaping:
    router:
        dedupe:
            enabled: true
"#;
    const SUBSCRIPTION: &str =
        "subscription { reviewAddedLooping(intervalInMs: 300) { id product { upc price } } }";

    #[ntex::test]
    async fn dedupe_does_not_share_subscription_events_across_scopes() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            Some(&subgraphs),
            "supergraph-authz.graphql",
            &["test_token_auth"],
            DEDUPE_CONFIG,
        )
        .await;

        // the explicit headers object keeps both operations' headers identical
        let mut reader = connect(&router).await;
        reader
            .init_with(Some(r#"{"token":"reader","headers":{}}"#))
            .await;
        let event = first_result(&mut reader, "1", SUBSCRIPTION).await;
        assert!(
            event["data"]["reviewAddedLooping"]["product"]["price"].is_number(),
            "{event}"
        );

        let mut shipping = connect(&router).await;
        shipping
            .init_with(Some(r#"{"token":"shipping","headers":{}}"#))
            .await;
        let event = first_result(&mut shipping, "1", SUBSCRIPTION).await;
        assert_eq!(denied(&event), ["reviewAddedLooping.product.price"], "{event}");
        assert!(
            event["data"]["reviewAddedLooping"]["product"]["price"].is_null(),
            "{event}"
        );
        assert_eq!(subgraphs.active_subscriptions(), 2);
    }

    #[ntex::test]
    async fn a_previous_jwt_operation_does_not_partition_subscription_dedupe() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            Some(&subgraphs),
            "supergraph-authz.graphql",
            &["test_token_auth"],
            &format!("{DEDUPE_CONFIG}{}", jwt_config(true)),
        )
        .await;

        let authorization = format!("Bearer {}", jwt_with_scopes("read:price"));
        let init = |token: &str| {
            json!({ "token": token, "headers": { "authorization": authorization } }).to_string()
        };
        let mut returning = connect(&router).await;
        returning.init_with(Some(&init("anonymous"))).await;
        let me = result(&mut returning, "1", "{ me { id } }").await;
        assert_eq!(me["data"]["me"]["id"].as_str(), Some("1"), "{me}");

        let mut fresh = connect(&router).await;
        fresh.init_with(Some(&init("anonymous"))).await;
        for client in [&mut returning, &mut fresh] {
            let event = first_result(client, "2", SUBSCRIPTION).await;
            assert!(
                event["data"]["reviewAddedLooping"]["product"]["price"].is_number(),
                "{event}"
            );
        }

        assert_eq!(subgraphs.active_subscriptions(), 1);

        let mut shipping = connect(&router).await;
        shipping.init_with(Some(&init("shipping"))).await;
        let event = first_result(&mut shipping, "1", SUBSCRIPTION).await;
        assert_eq!(denied(&event), ["reviewAddedLooping.product.price"], "{event}");
        assert_eq!(
            subgraphs.active_subscriptions(),
            2,
            "only the two JWT subscribers should share a stream"
        );
    }

    fn jwt_with_scopes(scopes: &str) -> String {
        let payload = json!({
            "sub": "user2",
            "iat": 1516239022,
            "exp": SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time after the epoch")
                .as_secs()
                + 3600,
            "scope": scopes,
        });
        encode::<Value>(
            &jsonwebtoken::Header {
                alg: jsonwebtoken::Algorithm::RS512,
                kid: Some("test_id".to_string()),
                ..Default::default()
            },
            &payload,
            &EncodingKey::from_rsa_pem(include_str!("../jwks.rsa512.pem").as_bytes())
                .expect("failed to read pem"),
        )
        .expect("failed to create token")
    }

    fn jwt_config(require_authentication: bool) -> String {
        format!(
            "jwt:\n    enabled: true\n    require_authentication: {require_authentication}\n    jwks_providers:\n        - source: file\n          path: jwks.rsa512.json"
        )
    }

    const AUTHZ_QUERY: &str = "{ me { id } topProducts(first: 1) { upc price shippingEstimate } }";

    #[ntex::test]
    async fn the_hook_authenticates_connections_when_jwt_is_optional() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            Some(&subgraphs),
            "supergraph-authz.graphql",
            &["test_token_auth"],
            &jwt_config(false),
        )
        .await;

        let mut client = connect(&router).await;
        client.init_with(Some(r#"{"token":"reader"}"#)).await;
        let result = result(&mut client, "1", AUTHZ_QUERY).await;
        assert_eq!(
            denied(&result),
            ["topProducts.shippingEstimate"],
            "{result}"
        );
    }

    #[ntex::test]
    async fn required_jwt_authentication_still_applies_to_every_operation() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            Some(&subgraphs),
            "supergraph-authz.graphql",
            &["test_token_auth"],
            &jwt_config(true),
        )
        .await;

        // with a JWT, the scopes the hook set replace the token's
        let mut client = connect(&router).await;
        let init = json!({
            "token": "reader",
            "authorization": format!("Bearer {}", jwt_with_scopes("read:shipping")),
        });
        client.init_with(Some(&init.to_string())).await;
        let result = result(&mut client, "1", AUTHZ_QUERY).await;
        assert_eq!(
            denied(&result),
            ["topProducts.shippingEstimate"],
            "{result}"
        );

        // without one, the operation is refused although the hook authenticated the connection
        let mut client = connect(&router).await;
        client.init_with(Some(r#"{"token":"reader"}"#)).await;
        client.subscribe("1", AUTHZ_QUERY).await;
        let close = client.until_close().await;
        assert_eq!(close.texts.len(), 1, "{close:?}");
        assert!(close.texts[0].contains(r#""type":"error""#), "{close:?}");
        assert_eq!(close.code, 4403, "{close:?}");
    }

    #[ntex::test]
    async fn an_invalid_response_closes_with_4500_and_reports_the_close_to_the_hook() {
        let router = router(
            None,
            "supergraph.graphql",
            &["test_end_recorder", "test_empty_response"],
            "",
        )
        .await;

        let mut client = connect(&router).await;
        client.init_with(Some(r#"{"id":"invalid-response"}"#)).await;
        client.subscribe("1", "{ topProducts { name } }").await;
        let close = client.until_close().await;
        assert!(close.texts.is_empty(), "{close:?}");
        assert_eq!(close.code, 4500);
        drop(client);
        wait_for(
            r#"end invalid-response acknowledged=true close=Some((4500, "Internal Server Error"))"#,
        )
        .await;
    }

    #[ntex::test]
    async fn an_operation_before_the_hooks_acknowledge_closes_with_4401() {
        let router = router(
            None,
            "supergraph.graphql",
            &["test_end_recorder", "test_pending"],
            "",
        )
        .await;

        tokio::time::timeout(Duration::from_secs(5), async {
            let mut client = connect(&router).await;
            client
                .send_init(Some(
                    r#"{"id":"early-operation","waitFor":"unauthorized close"}"#,
                ))
                .await;
            wait_for("pending early-operation").await;
            client.subscribe("1", "{ __typename }").await;

            let close = client.until_close().await;
            assert!(close.texts.is_empty(), "{close:?}");
            assert_eq!(close.code, 4401);

            // keep the socket open until the delayed hook returns
            record("unauthorized close".into());
            wait_for("dropped early-operation").await;
        })
        .await
        .expect("the router did not reject the early operation in time");
        wait_for(r#"end early-operation acknowledged=false close=Some((4401, "Unauthorized"))"#)
            .await;
    }

    #[ntex::test]
    async fn an_empty_close_while_the_hooks_run_prevents_acknowledgement() {
        let router = router(
            None,
            "supergraph.graphql",
            &["test_end_recorder", "test_pending"],
            "",
        )
        .await;

        let mut client = connect(&router).await;
        client
            .send_init(Some(r#"{"id":"empty-close","waitFor":"empty close echoed"}"#))
            .await;
        wait_for("pending empty-close").await;
        client.send(ws::Message::Close(None)).await;
        assert_eq!(client.next_frame().await, Some(ws::Frame::Close(None)));
        record("empty close echoed".into());

        wait_for("dropped empty-close").await;
        drop(client);
        wait_for("end empty-close acknowledged=false close=None").await;
    }

    #[ntex::test]
    async fn shutdown_while_the_hook_runs_prevents_acknowledgement() {
        let router = TestRouter::builder()
            .with_real_http_server()
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                websocket:
                    enabled: true
                    heartbeat: null
                plugins:
                    test_end_recorder:
                        enabled: true
                    test_pending:
                        enabled: true
                "#,
            )
            .register_plugin::<EndRecorderPlugin>()
            .register_plugin::<PendingPlugin>()
            .build()
            .start_without_healthcheck()
            .await;

        tokio::time::timeout(Duration::from_secs(5), async {
            let mut client = RawWebSocketClient::connect(router.real_serv().addr()).await;
            client
                .send_init(Some(r#"{"id":"shutdown","waitFor":"going away"}"#))
                .await;
            wait_for("pending shutdown").await;
            tokio::join!(router.real_serv().stop(), async {
                let close = client.until_close().await;
                assert_eq!(close.code, 1001);
                assert!(close.texts.is_empty(), "{close:?}");
                record("going away".into());
                wait_for("dropped shutdown").await;
                client.send(ws::Message::Close(None)).await;
            });
            assert!(
                recorded(r#"end shutdown acknowledged=false close=Some((1001, "Going away"))"#),
                "{:?}",
                EVENTS.lock().unwrap()
            );
        })
        .await
        .expect("the router and the connection did not stop in time");
    }

    #[ntex::test]
    async fn heartbeat_timeout_while_the_hook_runs_prevents_acknowledgement() {
        let router = router(
            None,
            "supergraph.graphql",
            &["test_end_recorder", "test_pending"],
            "    heartbeat:\n        interval: 100ms\n        timeout: 500ms\n        on_timeout: close",
        )
        .await;

        tokio::time::timeout(Duration::from_secs(5), async {
            let mut client = connect(&router).await;
            client
                .send_init(Some(r#"{"id":"heartbeat","waitFor":"heartbeat close"}"#))
                .await;
            wait_for("pending heartbeat").await;
            let close = client.until_close().await;
            assert_eq!(close.code, 1002);
            assert!(close.texts.is_empty(), "{close:?}");
            record("heartbeat close".into());
            wait_for("dropped heartbeat").await;
            client.send(ws::Message::Close(None)).await;
        })
        .await
        .expect("the heartbeat did not end the connection in time");
        wait_for(r#"end heartbeat acknowledged=false close=Some((1002, ""))"#).await;
    }

    #[ntex::test]
    async fn a_second_connection_init_while_the_hooks_run_closes_with_4429() {
        let router = router(
            None,
            "supergraph.graphql",
            &["test_end_recorder", "test_pending"],
            "",
        )
        .await;

        let mut client = connect(&router).await;
        client.send_init(Some(r#"{"id":"twice"}"#)).await;
        wait_for("pending twice").await;
        client.send_init(Some(r#"{"id":"twice-again"}"#)).await;

        let close = client.until_close().await;
        assert!(close.texts.is_empty(), "never acknowledged: {close:?}");
        assert_eq!(close.code, 4429);
        assert!(!recorded("hook twice-again"), "the hooks run once");

        drop(client);
        wait_for("dropped twice").await;
        wait_for(r#"end twice acknowledged=false close=Some((4429, "Too many initialisation requests"))"#).await;
    }

    /// Opens connections until one is accepted, the router frees a slot once it's done with
    /// a closed connection.
    async fn wait_for_a_slot(router: &TestRouter<Started>) -> RawWebSocketClient {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(connection) = router.try_ws().await {
                    return RawWebSocketClient::new(connection, Duration::from_secs(5));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the router did not free the connection's long-lived client slot")
    }

    #[ntex::test]
    async fn a_client_that_disconnects_while_the_hooks_run_releases_the_connection() {
        let router = router(
            None,
            "supergraph.graphql",
            &["test_end_recorder", "test_pending"],
            "traffic_shaping:\n    router:\n        max_long_lived_clients: 1",
        )
        .await;

        let mut client = connect(&router).await;
        client.send_init(Some(r#"{"id":"gone"}"#)).await;
        wait_for("pending gone").await;
        drop(client);

        wait_for("dropped gone").await;
        wait_for("end gone acknowledged=false close=None").await;
        wait_for_a_slot(&router).await;
    }

    #[ntex::test]
    async fn the_init_timeout_closes_4408_without_connection_init_and_4504_when_the_hooks_are_late()
    {
        let router = router(
            None,
            "supergraph.graphql",
            &["test_end_recorder", "test_pending"],
            "    connection_init_timeout: 2s\ntraffic_shaping:\n    router:\n        max_long_lived_clients: 2",
        )
        .await;

        let (silent, late) = tokio::time::timeout(Duration::from_secs(5), async {
            let mut silent_client = connect(&router).await;
            let mut late_client = connect(&router).await;
            // the hook would finish within a fresh timeout, but not the second left after init
            tokio::time::sleep(Duration::from_secs(1)).await;
            late_client
                .send_init(Some(r#"{"id":"late","delayMs":1500}"#))
                .await;
            wait_for("pending late").await;
            tokio::join!(silent_client.until_close(), late_client.until_close())
        })
        .await
        .expect("the router did not close both connections after the init timeout");
        assert!(silent.texts.is_empty(), "{silent:?}");
        assert_eq!(silent.code, 4408, "{silent:?}");
        assert!(late.texts.is_empty(), "never acknowledged: {late:?}");
        assert_eq!(late.code, 4504, "{late:?}");
        assert_eq!(
            late.reason.as_deref(),
            Some("Connection acknowledgement timeout")
        );

        // the router dropped the hook and let go of the connection
        wait_for("dropped late").await;
        wait_for(r#"end late acknowledged=false close=Some((4504, "Connection acknowledgement timeout"))"#).await;
        // the silent client's connection has no id, its hook would have recorded `hook `
        assert!(!recorded("hook "), "no hook ran for the silent client");
        let _first = wait_for_a_slot(&router).await;
        let _second = wait_for_a_slot(&router).await;
    }

    async fn send_after_close(conn: ws::WsConnection<ntex::io::Sealed>, code: u16, id: &str) {
        let (io, codec, _) = conn.into_inner();
        let close = io.recv(&codec).await.expect("failed to read close");
        assert!(matches!(
            close,
            Some(ws::Frame::Close(Some(reason))) if u16::from(reason.code) == code
        ));

        for text in [
            &json!({"type": "connection_init", "payload": {"id": id}}).to_string(),
            r#"{"type":"subscribe","id":"1","payload":{"query":"{ topProducts { name } }"}}"#,
        ] {
            io.send(ws::Message::Text(text.into()), &codec)
                .await
                .expect("failed to send a frame after close");
        }
        io.send(ws::Message::Close(None), &codec)
            .await
            .expect("failed to answer the close");

        // the original codec discards everything after a close frame
        let decoder = ws::Codec::new().set_client_mode();
        assert_eq!(io.recv(&decoder).await.expect("failed to read"), None);
    }

    #[ntex::test]
    async fn an_init_after_the_init_timeout_cannot_start_an_operation() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            Some(&subgraphs),
            "supergraph.graphql",
            &["test_end_recorder"],
            "    connection_init_timeout: 500ms\ntraffic_shaping:\n    router:\n        max_long_lived_clients: 1",
        )
        .await;

        tokio::time::timeout(Duration::from_secs(5), async {
            send_after_close(router.ws().await, 4408, "after-timeout").await;
        })
        .await
        .expect("the router did not close the connection");

        wait_for_a_slot(&router).await;
        assert!(!recorded("hook after-timeout"));
        assert!(subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .is_empty());
    }

    #[ntex::test]
    async fn the_hooks_do_not_run_when_the_subprotocol_is_refused() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(
            Some(&subgraphs),
            "supergraph.graphql",
            &["test_reject"],
            "traffic_shaping:\n    router:\n        max_long_lived_clients: 1",
        )
        .await;

        let ws_url = format!("ws://{}{}", router.serv().addr(), router.graphql_path());
        let cfg = ws::WsClientConfig::new()
            .set_protocols(["graphql-ws"])
            .expect("failed to set protocols");
        tokio::time::timeout(Duration::from_secs(5), async {
            let conn = ws::WsClient::new(ws_url.as_str(), cfg)
                .connect()
                .await
                .expect("failed to connect")
                .seal();
            send_after_close(conn, 4406, "refused-subprotocol").await;
        })
        .await
        .expect("the router did not close the connection");

        wait_for_a_slot(&router).await;
        assert!(subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .is_empty());
        assert!(!recorded("hook refused-subprotocol"));
    }
}
