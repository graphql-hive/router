use std::{sync::Arc, time::Duration};

use futures::{stream::BoxStream, StreamExt};
use hive_router::{
    async_trait,
    executor::{
        executors::{
            common::{SubgraphExecutionRequest, SubgraphExecutor, SubgraphExecutorBoxedArc},
            error::SubgraphExecutorError,
        },
        plugin_context::PluginRequestState,
        response::subgraph_response::SubgraphResponse,
    },
    http::Uri,
    plugins::{
        hooks::{
            on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
            on_subgraph_execute::{
                OnSubgraphExecuteStartHookPayload, OnSubgraphExecuteStartHookResult,
            },
        },
        plugin_trait::{RouterPlugin, StartHookPayload},
    },
    query_planner::state::supergraph_state::OperationKind,
};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct SubscriptionEventLimitConfig {
    /// How many events a subscription gets before it completes.
    pub max_events: usize,
}

pub struct SubscriptionEventLimitPlugin {
    max_events: usize,
}

#[async_trait]
impl RouterPlugin for SubscriptionEventLimitPlugin {
    type Config = SubscriptionEventLimitConfig;

    fn plugin_name() -> &'static str {
        "subscription_event_limit"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin(Self {
            max_events: payload.config()?.max_events,
        })
    }

    async fn on_subgraph_execute<'exec>(
        &'exec self,
        mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
    ) -> OnSubgraphExecuteStartHookResult<'exec> {
        // queries and mutations keep the router's executor
        if !is_subscription(&payload) {
            return payload.proceed();
        }

        // `on_subgraph_execute` runs once for a subscription, before the router subscribes to
        // the subgraph. The executor set here is the one the subscription's events come from.
        payload.executor = Arc::new(Box::new(EventLimitExecutor {
            inner: payload.executor,
            max_events: self.max_events,
        }));
        payload.proceed()
    }
}

fn is_subscription(payload: &OnSubgraphExecuteStartHookPayload<'_>) -> bool {
    let Ok(context) = payload.request_context.read() else {
        return false;
    };
    context.operation().kind() == Some(&OperationKind::Subscription)
}

/// Subscribes with the router's executor, and completes the subscription after `max_events`
/// events.
struct EventLimitExecutor {
    inner: SubgraphExecutorBoxedArc,
    max_events: usize,
}

#[async_trait]
impl SubgraphExecutor for EventLimitExecutor {
    fn executor_name(&self) -> &str {
        self.inner.executor_name()
    }

    fn endpoint(&self) -> &Uri {
        self.inner.endpoint()
    }

    async fn execute<'a>(
        &self,
        execution_request: SubgraphExecutionRequest<'a>,
        timeout: Option<Duration>,
        plugin_req_state: Option<&'a PluginRequestState<'a>>,
    ) -> Result<SubgraphResponse<'static>, SubgraphExecutorError> {
        self.inner
            .execute(execution_request, timeout, plugin_req_state)
            .await
    }

    async fn subscribe<'a>(
        &self,
        execution_request: SubgraphExecutionRequest<'a>,
        timeout: Option<Duration>,
    ) -> Result<
        BoxStream<'static, Result<SubgraphResponse<'static>, SubgraphExecutorError>>,
        SubgraphExecutorError,
    > {
        let events = self.inner.subscribe(execution_request, timeout).await?;
        Ok(events.take(self.max_events).boxed())
    }
}
