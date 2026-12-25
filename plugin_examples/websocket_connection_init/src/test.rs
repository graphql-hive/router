#[cfg(test)]
mod tests {
    use e2e::testkit::{websocket::RawWebSocketClient, Started, TestRouter, TestSubgraphs};
    use hive_router::{
        ntex,
        sonic_rs::{self, JsonValueTrait},
    };

    const CONFIG: &str = "../plugin_examples/websocket_connection_init/router.config.yaml";

    async fn router(subgraphs: &TestSubgraphs<Started>) -> TestRouter<Started> {
        TestRouter::builder()
            .with_subgraphs(subgraphs)
            .file_config(CONFIG)
            .register_plugin::<crate::plugin::WebSocketTokenAuthPlugin>()
            .build()
            .start()
            .await
    }

    async fn connect(router: &TestRouter<Started>) -> RawWebSocketClient {
        // leave init to the test so it can send its own token
        RawWebSocketClient::open(router, std::time::Duration::from_secs(5)).await
    }

    #[ntex::test]
    async fn a_known_token_authenticates_every_operation_of_the_connection() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(&subgraphs).await;

        let mut client = connect(&router).await;
        client.init_with(Some(r#"{"token":"reader-token"}"#)).await;

        for id in ["1", "2"] {
            client
                .subscribe(id, "{ me { id } topProducts(first: 1) { upc price } }")
                .await;
            let message: sonic_rs::Value =
                sonic_rs::from_str(&client.next_text().await).expect("a json message");
            let result = &message["payload"];
            assert!(result["errors"].is_null(), "{result}");
            assert_eq!(result["data"]["me"]["id"].as_str(), Some("1"), "{result}");
            assert!(
                result["data"]["topProducts"][0]["price"].is_number(),
                "{result}"
            );
            assert!(client.next_text().await.contains(r#""type":"complete""#));
        }

        // the same connection user reaches both query fetches and subscription setup
        client
            .subscribe("3", "subscription { reviewAdded(intervalInMs: 0) { id } }")
            .await;
        assert!(client.next_text().await.contains("reviewAdded"));
        for subgraph in ["products", "reviews"] {
            let requests = subgraphs.get_requests_log(subgraph).unwrap();
            assert_eq!(requests[0].headers["x-user-id"], "1");
        }
    }

    #[ntex::test]
    async fn connections_without_a_known_token_are_closed_before_the_acknowledgement() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = router(&subgraphs).await;

        for (payload, code, reason) in [
            (None, 4401, "Unauthorized"),
            (Some("{}"), 4401, "Unauthorized"),
            (Some(r#"{"token":42}"#), 4401, "Unauthorized"),
            (Some(r#"{"token":"unknown"}"#), 4403, "Unknown token"),
        ] {
            let mut client = connect(&router).await;
            client.send_init(payload).await;
            let close = client.until_close().await;
            assert!(close.texts.is_empty(), "no ack for {payload:?}: {close:?}");
            assert_eq!(close.code, Some(code), "{payload:?}");
            assert_eq!(close.reason.as_deref(), Some(reason), "{payload:?}");
        }
    }
}
