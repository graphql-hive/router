use std::sync::Arc;

use crate::{
    background_tasks::BackgroundTasksManager, config::HiveRouterConfig, configure_app,
    error::RouterInitError, invoke_shutdown_hooks, telemetry::Telemetry, PluginRegistry,
    RouterSharedState, SchemaState,
};

/// The router's state and background work, started from a config.
///
/// Shared by the HTTP server and the embedded [`Router`](crate::Router), so both start and
/// stop the same way. Background tasks run on the ntex runtime of the thread that starts it.
///
/// Internal: applications run the router through its binary, or through `Router`.
pub(crate) struct RouterRuntime {
    pub(crate) shared_state: Arc<RouterSharedState>,
    pub(crate) schema_state: Arc<SchemaState>,
    pub(crate) bg_tasks_manager: BackgroundTasksManager,
    telemetry: Telemetry,
}

impl RouterRuntime {
    /// Loads plugins, starts the background tasks and builds the router's state.
    ///
    /// `in_process`: the router is embedded in an application and runs operations on the
    /// application's runtime, not behind the HTTP server.
    pub(crate) async fn start(
        router_config: &'static HiveRouterConfig,
        telemetry: Telemetry,
        plugin_registry: PluginRegistry,
        in_process: bool,
    ) -> Result<Self, RouterInitError> {
        let mut bg_tasks_manager = BackgroundTasksManager::new();
        let (shared_state, schema_state) = configure_app(
            router_config,
            telemetry.context.clone(),
            &mut bg_tasks_manager,
            plugin_registry,
            in_process,
        )
        .await?;

        Ok(Self {
            shared_state,
            schema_state,
            bg_tasks_manager,
            telemetry,
        })
    }

    /// Stops the background tasks, flushes telemetry and runs the plugins' `on_shutdown`,
    /// in that order.
    pub(crate) async fn shutdown(mut self) {
        self.bg_tasks_manager.graceful_shutdown().await;
        self.telemetry.graceful_shutdown().await;
        invoke_shutdown_hooks(&self.shared_state).await;
    }
}
