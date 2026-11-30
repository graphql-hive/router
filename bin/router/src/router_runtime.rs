use std::sync::Arc;

use crate::{
    background_tasks::BackgroundTasksManager, config::HiveRouterConfig, configure_app_from_config,
    error::RouterInitError, invoke_shutdown_hooks, telemetry::Telemetry, PluginRegistry,
    RouterSharedState, SchemaState,
};

/// The router's state and background work, started from a config.
///
/// Shared by the HTTP server and the embedded [`Router`](crate::Router), so both start and
/// stop the same way. Background tasks run on the ntex runtime of the thread that starts it.
pub struct RouterRuntime {
    pub shared_state: Arc<RouterSharedState>,
    pub schema_state: Arc<SchemaState>,
    pub(crate) bg_tasks_manager: BackgroundTasksManager,
    telemetry: Telemetry,
}

impl RouterRuntime {
    /// Loads plugins, starts the background tasks and builds the router's state.
    pub async fn start(
        router_config: &'static HiveRouterConfig,
        telemetry: Telemetry,
        plugin_registry: PluginRegistry,
    ) -> Result<Self, RouterInitError> {
        let mut bg_tasks_manager = BackgroundTasksManager::new();
        let (shared_state, schema_state) = configure_app_from_config(
            router_config,
            telemetry.context.clone(),
            &mut bg_tasks_manager,
            plugin_registry,
        )
        .await?;

        Ok(Self {
            shared_state,
            schema_state,
            bg_tasks_manager,
            telemetry,
        })
    }

    pub fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    /// Stops the background tasks, flushes telemetry and runs the plugins' `on_shutdown`,
    /// in that order.
    pub async fn shutdown(mut self) {
        self.bg_tasks_manager.graceful_shutdown().await;
        self.telemetry.graceful_shutdown().await;
        invoke_shutdown_hooks(&self.shared_state).await;
    }
}
