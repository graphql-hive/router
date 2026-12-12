use crate::testkit::{
    otel::{spans_by_hive_kind as by_kind, CollectedSpan, OtlpCollector},
    some_header_map, ClientResponseExt, TestRouter, TestSubgraphs,
};

/// The `author` of every event comes from `accounts`. Those fetches run in the subscription's
/// producer after the handler returned, and still land under `graphql.execute`, in the
/// subscription's trace.
#[ntex::test]
async fn test_otlp_subscription_event_fetches_stay_in_the_trace() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();
    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_traces_endpoint();

    let subgraphs = TestSubgraphs::builder()
        .with_http_streaming_subscriptions_protocol(
            subgraphs::HTTPStreamingSubscriptionProtocol::SseOnly,
        )
        .build()
        .start()
        .await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {supergraph_path}

          subscriptions:
            enabled: true

          telemetry:
            tracing:
              exporters:
                - kind: otlp
                  endpoint: {otlp_endpoint}
                  protocol: http
                  batch_processor:
                    scheduled_delay: 50ms
                    max_export_timeout: 2s
      "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let response = router
        .send_graphql_request(
            "subscription { reviewAdded(intervalInMs: 0) { id author { name } } }",
            None,
            some_header_map! { http::header::ACCEPT => "text/event-stream" },
        )
        .await;
    assert_eq!(response.status(), 200);
    let body = response.string_body().await;
    assert!(body.contains("event: complete"), "{body}");

    let accounts = |spans: &[CollectedSpan]| {
        by_kind(spans, "graphql.subgraph.operation")
            .into_iter()
            .filter(|span| {
                span.attributes
                    .get("hive.graphql.subgraph.name")
                    .is_some_and(|name| name == "accounts")
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let spans = otlp_collector
        .wait_for_spans(|spans| {
            !by_kind(spans, "graphql.execute").is_empty() && !accounts(spans).is_empty()
        })
        .await;
    let execute = by_kind(&spans, "graphql.execute")[0];
    for span in accounts(&spans) {
        assert_eq!(span.trace_id, execute.trace_id);
        assert_eq!(span.parent_span_id, execute.id);
    }
}
