#[cfg(test)]
mod tests {
    use e2e::testkit::{TestRouter, TestSubgraphs};
    use futures::StreamExt;
    use hive_router::{
        executor::executors::{
            graphql_transport_ws::{ConnectionInitPayload, SubscribePayload},
            websocket_client::WsClient,
        },
        ntex::{self, ws},
        sonic_rs::json,
    };
    use std::collections::HashMap;

    const CONFIG: &str = "../plugin_examples/websocket_connection_init/router.config.yaml";

    #[ntex::test]
    async fn acknowledges_a_connection_with_the_field() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config(CONFIG)
            .register_plugin::<crate::plugin::RequireConnectionInitFieldPlugin>()
            .build()
            .start()
            .await;

        let mut client = WsClient::new(router.ws().await)
            .init(Some(ConnectionInitPayload::new(HashMap::from([(
                "token".to_string(),
                json!("abc"),
            )]))))
            .await
            .expect("the connection should be acknowledged");

        let response = client
            .subscribe(
                SubscribePayload {
                    query: "{ topProducts { name } }".to_string(),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("failed to subscribe")
            .next()
            .await
            .expect("expected a response")
            .expect("websocket response failed");
        assert!(response.errors.is_none(), "{:?}", response.errors);
    }

    #[ntex::test]
    async fn closes_a_connection_without_the_field_before_acknowledging() {
        let router = TestRouter::builder()
            .file_config(CONFIG)
            .register_plugin::<crate::plugin::RequireConnectionInitFieldPlugin>()
            .build()
            .start()
            .await;

        for payload in ["null", "{}", r#"{"token":""}"#, r#"{"other":"abc"}"#] {
            let conn = router.ws().await;
            let sink = conn.sink();
            let mut receiver = conn.receiver();
            sink.send(ws::Message::Text(
                format!(r#"{{"type":"connection_init","payload":{payload}}}"#).into(),
            ))
            .await
            .expect("failed to send connection_init");

            let close = loop {
                match receiver.next().await {
                    Some(Ok(ws::Frame::Close(close))) => break close,
                    Some(Ok(ws::Frame::Text(text))) => {
                        panic!("expected no message before the close, got {text:?}")
                    }
                    Some(Ok(_)) => {}
                    other => panic!("the connection ended without a close frame: {other:?}"),
                }
            };
            assert_eq!(
                close,
                Some(ws::CloseReason {
                    code: ws::CloseCode::from(4403),
                    description: Some("Forbidden".to_string()),
                }),
                "payload {payload}"
            );
        }
    }
}
