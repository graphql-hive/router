use std::sync::Arc;

use crate::background_tasks::BackgroundTasksManager;
use crate::config::{subscriptions::EventProviderConfig, HiveRouterConfig};
use crate::executor::executors::event_provider::EventProviders;
use crate::executor::{
    hooks::on_plugin_init::{BackgroundTaskRegistration, OnPluginInitPayload},
    plugin_trait::{RouterPlugin, RouterPluginBoxed},
};
use crate::telemetry::logging::targets;
use tracing::{error, info, warn};

type PluginFactory = Box<
    dyn Fn(
            &serde_json::Value,
            &HiveRouterConfig,
            &mut Vec<BackgroundTaskRegistration>,
            &mut EventProviders,
        ) -> Result<Option<RouterPluginBoxed>, PluginRegistryError>
        + Send
        + Sync,
>;

pub struct PluginRegistry {
    registered_plugins: Vec<(&'static str, PluginFactory)>,
}

impl Default for PluginRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PluginRegistryError {
    /// Holds the plugin's error message, so the error can be sent across threads even when
    /// the plugin's own error type can't.
    #[error("Failed to initialize the plugin '{0}': {1}")]
    Initialization(&'static str, String),
    #[error(
        "Plugin '{0}' is not registered in the registry but is specified in the configuration"
    )]
    MissingInRegistry(String),
    #[error("Event provider '{name}' requires plugin '{plugin}' to be configured and enabled")]
    EventProviderPluginDisabled { name: String, plugin: String },
    #[error("Plugin '{plugin}' did not register event provider '{name}'")]
    EventProviderNotRegistered { name: String, plugin: String },
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self {
            registered_plugins: Vec::new(),
        }
    }
    pub fn register<P: RouterPlugin>(mut self) -> Self {
        let plugin_name = P::plugin_name();
        self.registered_plugins.push((
            plugin_name,
            Box::new(
                |plugin_config: &serde_json::Value,
                 router_config: &HiveRouterConfig,
                 background_tasks: &mut Vec<BackgroundTaskRegistration>,
                 event_providers: &mut EventProviders| {
                    let payload = OnPluginInitPayload::staged(
                        plugin_config,
                        router_config,
                        background_tasks,
                        event_providers,
                    );
                    let plugin = P::on_plugin_init(payload).map_err(|err| {
                        PluginRegistryError::Initialization(plugin_name, err.to_string())
                    })?;
                    Ok(Option::map(plugin, |p| Box::new(p) as RouterPluginBoxed))
                },
            ),
        ));
        self
    }

    /// Initializes the enabled plugins in registration order.
    ///
    /// Event providers the plugins register are checked against `event_providers` and then
    /// dropped, because only the router's own startup keeps them. Run the router through
    /// [`crate::router_entrypoint`] to serve event subscriptions. The embedded router doesn't
    /// support subscriptions.
    pub fn initialize_plugins(
        &self,
        router_config: &HiveRouterConfig,
        bg_tasks_manager: &mut BackgroundTasksManager,
    ) -> Result<Option<Arc<Vec<RouterPluginBoxed>>>, PluginRegistryError> {
        self.initialize_plugins_with_providers(
            router_config,
            bg_tasks_manager,
            &mut EventProviders::new(),
        )
    }

    pub(crate) fn initialize_plugins_with_providers(
        &self,
        router_config: &HiveRouterConfig,
        bg_tasks_manager: &mut BackgroundTasksManager,
        event_providers: &mut EventProviders,
    ) -> Result<Option<Arc<Vec<RouterPluginBoxed>>>, PluginRegistryError> {
        for (name, EventProviderConfig::Plugin { plugin }) in &router_config.event_providers {
            if !router_config
                .plugins
                .get(plugin)
                .is_some_and(|config| config.enabled)
            {
                return Err(PluginRegistryError::EventProviderPluginDisabled {
                    name: name.clone(),
                    plugin: plugin.clone(),
                });
            }
        }

        let mut plugins_unordered = Vec::with_capacity(router_config.plugins.len());

        for (plugin_name, plugin_config_value) in router_config.plugins.iter() {
            if !plugin_config_value.enabled {
                continue;
            }
            if let Some(factory) = self
                .registered_plugins
                .iter()
                .find_map(|(name, factory)| (*name == plugin_name).then_some(factory))
            {
                let mut background_tasks = Vec::new();
                let mut staged = EventProviders::new();
                let plugin_init_result = factory(
                    &plugin_config_value.config,
                    router_config,
                    &mut background_tasks,
                    &mut staged,
                );
                match plugin_init_result {
                    Err(plugin_init_error) => {
                        if plugin_config_value.warn_on_error {
                            warn!(target: targets::PLUGIN_SYSTEM, error = ?plugin_init_error, "plugin initialization error");

                            continue;
                        } else {
                            error!(target: targets::PLUGIN_SYSTEM, error = ?plugin_init_error, "plugin initialization error");

                            return Err(plugin_init_error);
                        }
                    }
                    Ok(maybe_plugin) => {
                        if let Some(plugin) = maybe_plugin {
                            info!(target: targets::PLUGIN_SYSTEM, plugin_name, "plugin successfully enabled");
                            event_providers.extend(staged);
                            for register in background_tasks {
                                register(bg_tasks_manager);
                            }
                            plugins_unordered.push((plugin_name.as_str(), plugin));
                        } else {
                            warn!(target: targets::PLUGIN_SYSTEM, plugin_name, "plugin disabled during initialization");
                        }
                    }
                }
            } else {
                return Err(PluginRegistryError::MissingInRegistry(
                    plugin_name.to_string(),
                ));
            }
        }

        for (name, EventProviderConfig::Plugin { plugin }) in &router_config.event_providers {
            if !event_providers.contains_key(name) {
                return Err(PluginRegistryError::EventProviderNotRegistered {
                    name: name.clone(),
                    plugin: plugin.clone(),
                });
            }
        }

        let mut plugins_ordered = Vec::with_capacity(plugins_unordered.len());
        // Plugins should be ordered by its order in the registration
        for (plugin_name, _factory) in self.registered_plugins.iter() {
            let position = plugins_unordered
                .iter()
                .position(|(name, _factory)| name == plugin_name);
            if let Some(position) = position {
                let (_name, plugin) = plugins_unordered.remove(position);
                plugins_ordered.push(plugin);
            }
        }

        if plugins_ordered.is_empty() {
            Ok(None)
        } else {
            Ok(Some(plugins_ordered.into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::background_tasks::BackgroundTasksManager;
    use crate::config::{HiveRouterConfig, PluginConfig};
    use crate::executor::{
        hooks::{
            on_graphql_params::{
                GraphQLParams, OnGraphQLParamsStartHookPayload, OnGraphQLParamsStartHookResult,
            },
            on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
        },
        plugin_context::{PluginContext, RouterHttpRequest},
        plugin_trait::{RouterPlugin, StartHookPayload},
        plugins::hooks,
        request_context::SharedRequestContext,
    };
    use ntex::router::Path;

    use crate::PluginRegistry;

    #[ntex::test]
    async fn keeps_the_order_of_registration() {
        #[derive(Default)]
        struct TestPlugin1;
        #[async_trait::async_trait]
        impl RouterPlugin for TestPlugin1 {
            type Config = ();
            fn plugin_name() -> &'static str {
                "TestPlugin1"
            }
            fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
                payload.initialize_plugin_with_defaults()
            }
            async fn on_graphql_params<'exec>(
                &'exec self,
                payload: OnGraphQLParamsStartHookPayload<'exec>,
            ) -> OnGraphQLParamsStartHookResult<'exec> {
                payload
                    .with_graphql_params(GraphQLParams {
                        query: Some("TestPlugin1".into()),
                        ..Default::default()
                    })
                    .proceed()
            }
        }
        #[derive(Default)]
        struct TestPlugin2;
        #[async_trait::async_trait]
        impl RouterPlugin for TestPlugin2 {
            type Config = ();
            fn plugin_name() -> &'static str {
                "TestPlugin2"
            }
            fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
                payload.initialize_plugin_with_defaults()
            }
            async fn on_graphql_params<'exec>(
                &'exec self,
                payload: OnGraphQLParamsStartHookPayload<'exec>,
            ) -> OnGraphQLParamsStartHookResult<'exec> {
                payload
                    .with_graphql_params(GraphQLParams {
                        query: Some("TestPlugin2".into()),
                        ..Default::default()
                    })
                    .proceed()
            }
        }
        #[derive(Default)]
        struct TestPlugin3;
        #[async_trait::async_trait]
        impl RouterPlugin for TestPlugin3 {
            type Config = ();
            fn plugin_name() -> &'static str {
                "TestPlugin3"
            }
            fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
                payload.initialize_plugin_with_defaults()
            }
            async fn on_graphql_params<'exec>(
                &'exec self,
                payload: OnGraphQLParamsStartHookPayload<'exec>,
            ) -> OnGraphQLParamsStartHookResult<'exec> {
                payload
                    .with_graphql_params(GraphQLParams {
                        query: Some("TestPlugin3".into()),
                        ..Default::default()
                    })
                    .proceed()
            }
        }

        let registry = PluginRegistry::new()
            .register::<TestPlugin1>()
            .register::<TestPlugin2>()
            .register::<TestPlugin3>();

        let bg_tasks_manager = &mut BackgroundTasksManager::default();
        let mut router_config = HiveRouterConfig::default();
        router_config.plugins = HashMap::from_iter(
            vec![
                (
                    "TestPlugin2".into(),
                    PluginConfig {
                        enabled: true,
                        ..Default::default()
                    },
                ),
                (
                    "TestPlugin3".into(),
                    PluginConfig {
                        enabled: true,
                        ..Default::default()
                    },
                ),
                (
                    "TestPlugin1".into(),
                    PluginConfig {
                        enabled: true,
                        ..Default::default()
                    },
                ),
            ]
            .into_iter(),
        );
        let plugins = registry
            .initialize_plugins(&router_config, bg_tasks_manager)
            .expect("Plugins should be initialized successfully")
            .expect("Plugins should exist");
        let uri: ntex::url::Url = "http://example.com/graphql".parse().unwrap();
        let path: Path<ntex::url::Url> = Path::new(uri.clone());
        let fake_request = RouterHttpRequest {
            uri: &uri,
            method: &http::Method::POST,
            version: http::Version::HTTP_11,
            headers: &ntex::http::HeaderMap::new(),
            path: "/graphql",
            query_string: "",
            match_info: &path,
        };
        let plugin_context = PluginContext::default();
        let request_context = SharedRequestContext::default();
        let mut plugin_names: Vec<String> = vec![];
        for plugin in plugins.iter() {
            let payload = OnGraphQLParamsStartHookPayload {
                router_http_request: &fake_request,
                context: &plugin_context,
                request_context: request_context.for_plugin::<hooks::OnGraphqlParams>(),
                body: Default::default(),
                graphql_params: None,
            };
            let result = plugin.on_graphql_params(payload).await;
            plugin_names.push(
                result
                    .payload
                    .graphql_params
                    .unwrap()
                    .query
                    .unwrap()
                    .to_string(),
            );
        }
        assert_eq!(
            plugin_names,
            vec!["TestPlugin1", "TestPlugin2", "TestPlugin3"]
        );
    }

    #[ntex::test]
    async fn exposes_router_config_during_init() {
        use std::sync::Mutex;

        static SEEN_GRAPHQL_PATH: Mutex<Option<String>> = Mutex::new(None);

        #[derive(Default)]
        struct TestPlugin;
        #[async_trait::async_trait]
        impl RouterPlugin for TestPlugin {
            type Config = ();
            fn plugin_name() -> &'static str {
                "TestPlugin"
            }
            fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
                *SEEN_GRAPHQL_PATH.lock().unwrap() =
                    Some(payload.router_config().graphql_path().to_string());
                payload.initialize_plugin_with_defaults()
            }
        }

        let registry = PluginRegistry::new().register::<TestPlugin>();
        let bg_tasks_manager = &mut BackgroundTasksManager::default();
        let mut router_config = HiveRouterConfig::default();
        router_config.plugins = HashMap::from_iter(vec![(
            "TestPlugin".into(),
            PluginConfig {
                enabled: true,
                ..Default::default()
            },
        )]);

        registry
            .initialize_plugins(&router_config, bg_tasks_manager)
            .expect("Plugins should be initialized successfully")
            .expect("Plugins should exist");

        assert_eq!(
            SEEN_GRAPHQL_PATH.lock().unwrap().as_deref(),
            Some(router_config.graphql_path())
        );
    }
}
