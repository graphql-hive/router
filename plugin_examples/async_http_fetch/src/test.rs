#[cfg(test)]
mod tests {
    use e2e::{
        mockito,
        testkit::{TestRouter, TestSubgraphs},
    };
    use hive_router::{ntex, sonic_rs};

    #[ntex::test]
    async fn awaits_upstream_fetch_before_the_request_continues() {
        let mut server = mockito::Server::new_async().await;
        let greeting_mock = server
            .mock("GET", "/greeting")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(sonic_rs::json!({ "greeting": "hello from upstream" }).to_string())
            .expect(1)
            .create_async()
            .await;

        let subgraphs = TestSubgraphs::builder().build().start().await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .skip_wait_for_healthy_on_start()
            .skip_wait_for_ready_on_start()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: ../../e2e/supergraph.graphql
                plugins:
                    async_http_fetch:
                        enabled: true
                        config:
                            upstream_url: "http://{}/greeting"
                "#,
                server.host_with_port()
            ))
            .register_plugin::<crate::plugin::AsyncHttpFetchPlugin>()
            .build()
            .start()
            .await;

        // readiness probes would hit the plugin and the mock, so wait on the schema state instead
        hive_router::tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while router.schema_state().configured_runtime().is_none() {
                hive_router::tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("supergraph did not load in time");

        let res = router
            .send_graphql_request("{ me { name } }", None, None)
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");
        assert_eq!(
            res.headers().get("x-fetched-greeting").unwrap(),
            "hello from upstream"
        );

        greeting_mock.assert_async().await;
    }
}
