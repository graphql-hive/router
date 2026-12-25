#[cfg(test)]
mod tests {
    use e2e::testkit::{ClientResponseExt, Started, TestRouter, TestSubgraphs};
    use hive_router::{
        http::{header::ACCEPT, HeaderMap, HeaderValue},
        ntex, tokio,
    };

    async fn router() -> (TestSubgraphs<Started>, TestRouter<Started>) {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("../plugin_examples/subscription_event_limit/router.config.yaml")
            .register_plugin::<crate::plugin::SubscriptionEventLimitPlugin>()
            .build()
            .start()
            .await;
        (subgraphs, router)
    }

    #[ntex::test]
    async fn completes_a_subscription_after_max_events() {
        let (_subgraphs, router) = router().await;

        let body = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let res = router
                .send_graphql_request(
                    "subscription { reviewAdded(intervalInMs: 0) { id } }",
                    None,
                    Some(HeaderMap::from_iter([(
                        ACCEPT,
                        HeaderValue::from_static("text/event-stream"),
                    )])),
                )
                .await;
            assert!(res.status().is_success(), "Expected 200 OK");
            res.string_body().await
        })
        .await
        .expect("the subscription should complete within 5s");

        assert_eq!(
            body,
            r#"event: next
data: {"data":{"reviewAdded":{"id":"1"}}}

event: next
data: {"data":{"reviewAdded":{"id":"2"}}}

event: complete

"#
        );
    }

    #[ntex::test]
    async fn leaves_queries_alone() {
        let (subgraphs, router) = router().await;

        let res = router
            .send_graphql_request("{ users { id } }", None, None)
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");
        let body = res.string_body().await;
        assert!(body.contains(r#""users":[{"id""#), "{body}");
        assert_eq!(subgraphs.get_requests_log("accounts").unwrap().len(), 1);
    }
}
