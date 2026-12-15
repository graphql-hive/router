//! Subgraph hooks of plugins, and the subgraph requests and responses they see or replace.

/// An executor a plugin puts in place answers with `data` only (no body): the run reads it
#[cfg(test)]
mod replaced_executor_without_bytes {
    use std::borrow::Cow;
    use std::time::Duration;

    use futures::stream::BoxStream;
    use hive_router::executor::executors::common::{SubgraphExecutionRequest, SubgraphExecutor};
    use hive_router::executor::executors::error::SubgraphExecutorError;
    use hive_router::executor::response::subgraph_response::SubgraphResponse;
    use hive_router::executor::response::value::Value;
    use hive_router::plugins::hooks::on_plugin_init::{OnPluginInitPayload, OnPluginInitResult};
    use hive_router::plugins::hooks::on_subgraph_execute::{
        OnSubgraphExecuteStartHookPayload, OnSubgraphExecuteStartHookResult,
    };
    use hive_router::plugins::plugin_context::PluginRequestState;
    use hive_router::plugins::plugin_trait::{RouterPlugin, StartHookPayload};

    use crate::testkit::{ClientResponseExt, TestRouter, TestSubgraphs};

    /// Answers every request with `{"me":{"id":"plugged"}}`, as a value, the way a custom
    /// executor builds a response
    struct StaticExecutor {
        endpoint: http::Uri,
    }

    #[hive_router::async_trait]
    impl SubgraphExecutor for StaticExecutor {
        fn executor_name(&self) -> &str {
            "static"
        }

        fn endpoint(&self) -> &http::Uri {
            &self.endpoint
        }

        async fn execute<'a>(
            &self,
            _execution_request: SubgraphExecutionRequest<'a>,
            _timeout: Option<Duration>,
            _plugin_req_state: Option<&'a PluginRequestState<'a>>,
        ) -> Result<SubgraphResponse<'static>, SubgraphExecutorError> {
            Ok(SubgraphResponse {
                data: Value::Object(vec![(
                    "me",
                    Value::Object(vec![("id", Value::String(Cow::Borrowed("plugged")))]),
                )]),
                ..Default::default()
            })
        }

        async fn subscribe<'a>(
            &self,
            _execution_request: SubgraphExecutionRequest<'a>,
            _timeout: Option<Duration>,
        ) -> Result<
            BoxStream<'static, Result<SubgraphResponse<'static>, SubgraphExecutorError>>,
            SubgraphExecutorError,
        > {
            unimplemented!("not used by the test")
        }
    }

    #[derive(Default)]
    struct ReplaceAccountsExecutor;

    #[hive_router::async_trait]
    impl RouterPlugin for ReplaceAccountsExecutor {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_replace_accounts_executor"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_subgraph_execute<'exec>(
            &'exec self,
            mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
        ) -> OnSubgraphExecuteStartHookResult<'exec> {
            if payload.subgraph_name == "accounts" {
                payload.executor = StaticExecutor {
                    endpoint: http::Uri::from_static("http://static.local/accounts"),
                }
                .to_boxed_arc();
            }
            payload.proceed()
        }
    }

    #[ntex::test]
    async fn replaced_executor_answer_is_used() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                plugins:
                    test_replace_accounts_executor:
                        enabled: true
                "#,
            )
            .register_plugin::<ReplaceAccountsExecutor>()
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ me { id } }", None, None)
            .await;
        assert_eq!(res.status().as_u16(), 200);
        let body = sonic_rs::to_string(&res.json_body().await).unwrap();
        println!("plugins_1 body: {body}");
        assert_eq!(body, r#"{"data":{"me":{"id":"plugged"}}}"#);
    }
}

/// `on_subgraph_http_request` reads the subgraph query from the request
#[cfg(test)]
mod http_request_hook_reads_query {
    use std::sync::Mutex;

    use hive_router::plugins::hooks::on_plugin_init::{OnPluginInitPayload, OnPluginInitResult};
    use hive_router::plugins::hooks::on_subgraph_http_request::{
        OnSubgraphHttpRequestHookPayload, OnSubgraphHttpRequestHookResult,
    };
    use hive_router::plugins::plugin_trait::{RouterPlugin, StartHookPayload};

    use crate::testkit::{TestRouter, TestSubgraphs};

    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

    #[derive(Default)]
    struct RecordQuery;

    #[hive_router::async_trait]
    impl RouterPlugin for RecordQuery {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_record_http_query"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_subgraph_http_request<'exec>(
            &'exec self,
            payload: OnSubgraphHttpRequestHookPayload<'exec>,
        ) -> OnSubgraphHttpRequestHookResult<'exec> {
            let query = payload.execution_request.query().to_string();
            SEEN.lock().unwrap().push(query);
            payload.proceed()
        }
    }

    #[ntex::test]
    async fn http_request_hook_sees_the_query() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                plugins:
                    test_record_http_query:
                        enabled: true
                "#,
            )
            .register_plugin::<RecordQuery>()
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ me { id } }", None, None)
            .await;
        assert_eq!(res.status().as_u16(), 200);
        let seen = SEEN.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert!(
            seen[0].contains("me"),
            "query seen by the hook: {:?}",
            seen[0]
        );
    }
}
