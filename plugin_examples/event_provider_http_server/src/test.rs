#[cfg(test)]
mod tests {
    use std::time::Duration;

    use e2e::testkit::TestRouter;
    use futures::StreamExt;
    use hive_router::{
        executor::executors::{graphql_transport_ws::SubscribePayload, websocket_client::WsClient},
        http::StatusCode,
        ntex, sonic_rs,
    };

    #[ntex::test]
    async fn delivers_an_http_message_to_a_websocket_subscription() {
        let router = TestRouter::builder()
            .inline_config(include_str!("../router.config.yaml"))
            .register_plugin::<crate::plugin::EventProviderHttpServerPlugin>()
            .build()
            .start()
            .await;
        let mut client = WsClient::new(router.ws().await).init(None).await.unwrap();
        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: "subscription { updates(ids: [7]) { id price } }".into(),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            // graphql-ws does not acknowledge individual subscriptions
            loop {
                let response = router
                    .serv()
                    .post("/event-provider/bus/quote:7")
                    .send_body(r#"{"id":7,"price":"4.20"}"#)
                    .await
                    .unwrap();
                match response.status() {
                    StatusCode::ACCEPTED => break,
                    StatusCode::NOT_FOUND => continue,
                    status => panic!("unexpected publish status: {status}"),
                }
            }
            let response = stream.next().await.unwrap().unwrap();
            let body: sonic_rs::Value =
                sonic_rs::from_slice(response.bytes.as_deref().unwrap()).unwrap();
            assert_eq!(
                body,
                sonic_rs::json!({"data":{"updates":{"id":"7","price":"4.20"}}})
            );
        })
        .await
        .expect("event was not delivered");
    }
}
