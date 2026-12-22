#[cfg(test)]
mod tests {
    use std::time::Duration;

    use e2e::testkit::{Started, TestRouter};
    use futures::StreamExt;
    use hive_router::config::traffic_shaping::DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT;
    use hive_router::{
        executor::executors::{graphql_transport_ws::SubscribePayload, websocket_client::WsClient},
        http::StatusCode,
        ntex, sonic_rs,
    };

    async fn publish(router: &TestRouter<Started>, path: &str, body: &'static str) -> StatusCode {
        router
            .serv()
            .post(path)
            .send_body(body)
            .await
            .unwrap()
            .status()
    }

    // subscribes to `updates(ids: [id])`, publishes to `path` and expects the event back
    async fn round_trip(id: &str, path: &str, body: &'static str, expected: sonic_rs::Value) {
        let router = TestRouter::builder()
            .inline_config(include_str!("../router.config.yaml"))
            .register_plugin::<crate::plugin::EventProviderHttpServerPlugin>()
            .build()
            .start()
            .await;
        let mut client = WsClient::new(router.ws().await).init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT).await.unwrap();
        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: format!("subscription {{ updates(ids: [\"{id}\"]) {{ id price }} }}"),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            // graphql-ws does not acknowledge individual subscriptions
            loop {
                match publish(&router, path, body).await {
                    StatusCode::ACCEPTED => break,
                    StatusCode::NOT_FOUND => continue,
                    status => panic!("unexpected publish status: {status}"),
                }
            }
            let response = stream.next().await.unwrap().unwrap();
            let body: sonic_rs::Value =
                sonic_rs::from_slice(response.bytes.as_deref().unwrap()).unwrap();
            assert_eq!(body, expected);
        })
        .await
        .expect("event was not delivered");
    }

    #[ntex::test]
    async fn delivers_an_http_message_to_a_websocket_subscription() {
        round_trip(
            "7",
            "/event-provider/bus/quote:7",
            r#"{"id":7,"price":"4.20"}"#,
            sonic_rs::json!({"data":{"updates":{"id":"7","price":"4.20"}}}),
        )
        .await;
    }

    #[ntex::test]
    async fn times_out_a_stalled_publish_body() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpStream,
        };

        let router = TestRouter::builder()
            .inline_config(format!(
                "{}\ntraffic_shaping:\n  router:\n    body_read_timeout: 100ms",
                include_str!("../router.config.yaml")
            ))
            .register_plugin::<crate::plugin::EventProviderHttpServerPlugin>()
            .build()
            .start()
            .await;
        let mut stream = TcpStream::connect(router.serv().addr()).await.unwrap();
        stream.write_all(b"POST /event-provider/bus/quote:7 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\n{").await.unwrap();
        let mut status = [0; 12];
        tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut status))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&status, b"HTTP/1.1 408");
    }

    #[ntex::test]
    async fn decodes_percent_encoded_channels() {
        round_trip(
            "a b",
            "/event-provider/bus/quote:a%20b",
            r#"{"id":"a b","price":"1"}"#,
            sonic_rs::json!({"data":{"updates":{"id":"a b","price":"1"}}}),
        )
        .await;
    }
}
