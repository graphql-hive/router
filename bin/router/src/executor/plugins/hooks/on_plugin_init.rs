use std::{collections::hash_map::Entry, error::Error, sync::Arc};

use crate::background_tasks::{BackgroundTask, BackgroundTasksManager};
use crate::config::{subscriptions::EventProviderConfig, HiveRouterConfig};
use crate::executor::executors::event_provider::{EventProvider, EventProviders};
use crate::executor::plugin_trait::RouterPlugin;
use crate::BoxError;

pub(crate) type BackgroundTaskRegistration =
    Box<dyn FnOnce(&mut BackgroundTasksManager) + Send + Sync>;

/// Where a payload sends background tasks and event providers.
enum Registrations<'a> {
    // the public `new`: tasks start right away and there's nowhere to put providers
    Direct(&'a mut BackgroundTasksManager),
    // the plugin registry: both are committed only if the plugin initializes
    Staged {
        background_tasks: &'a mut Vec<BackgroundTaskRegistration>,
        event_providers: &'a mut EventProviders,
    },
}

pub struct OnPluginInitPayload<'a, TRouterPlugin: RouterPlugin> {
    config: &'a serde_json::Value,
    router_config: &'a HiveRouterConfig,
    registrations: Registrations<'a>,
    phantom: std::marker::PhantomData<TRouterPlugin>,
}

pub type OnPluginInitResult<TRouterPlugin> = Result<Option<TRouterPlugin>, Box<dyn Error>>;

impl<'a, TRouterPlugin> OnPluginInitPayload<'a, TRouterPlugin>
where
    TRouterPlugin: RouterPlugin,
{
    /// Creates a payload that starts background tasks right away. Event providers can't be
    /// registered through it, because only the router's plugin registry collects them.
    pub fn new(
        config: &'a serde_json::Value,
        router_config: &'a HiveRouterConfig,
        bg_tasks_manager: &'a mut BackgroundTasksManager,
    ) -> Self {
        Self {
            config,
            router_config,
            registrations: Registrations::Direct(bg_tasks_manager),
            phantom: std::marker::PhantomData,
        }
    }

    pub(crate) fn staged(
        config: &'a serde_json::Value,
        router_config: &'a HiveRouterConfig,
        background_tasks: &'a mut Vec<BackgroundTaskRegistration>,
        event_providers: &'a mut EventProviders,
    ) -> Self {
        Self {
            config,
            router_config,
            registrations: Registrations::Staged {
                background_tasks,
                event_providers,
            },
            phantom: std::marker::PhantomData,
        }
    }

    /// Read-only access to the fully resolved router configuration.
    /// Useful for plugins that need to adapt their behavior based on
    /// router-wide settings (e.g. the configured GraphQL path or telemetry setup).
    pub fn router_config(&self) -> &HiveRouterConfig {
        self.router_config
    }

    /// Names bound to this plugin via `event_providers.<name>: { kind: plugin, plugin: <this plugin> }`.
    pub fn event_provider_names(&self) -> impl Iterator<Item = &'a str> + 'a {
        self.router_config
            .event_providers
            .iter()
            .filter_map(|(name, config)| match config {
                EventProviderConfig::Plugin { plugin }
                    if plugin == TRouterPlugin::plugin_name() =>
                {
                    Some(name.as_str())
                }
                _ => None,
            })
    }

    /// Registers a provider for the lifetime of the router, across supergraph reloads.
    /// The name must be bound to this plugin and registered exactly once. Registrations
    /// take effect only if the plugin initializes successfully and remains enabled.
    pub fn register_event_provider(
        &mut self,
        name: impl Into<String>,
        provider: Arc<dyn EventProvider>,
    ) -> Result<(), Box<dyn Error>> {
        let name = name.into();
        if !self.event_provider_names().any(|bound| bound == name) {
            let plugin_name = TRouterPlugin::plugin_name();
            return Err(
                format!("Event provider '{name}' is not bound to plugin '{plugin_name}'").into(),
            );
        }
        let Registrations::Staged {
            event_providers, ..
        } = &mut self.registrations
        else {
            return Err(
                "Event providers can only be registered by the router's plugin registry".into(),
            );
        };
        match event_providers.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(provider);
                Ok(())
            }
            Entry::Occupied(entry) => {
                Err(format!("Event provider '{}' is already registered", entry.key()).into())
            }
        }
    }

    /// Parse the plugin config into the expected config struct for the plugin.
    /// The plugin can choose when and if to call this method.
    ///
    /// [Refer to the docs for more details](https://the-guild.dev/graphql/hive/docs/router/extensibility/plugin_system#configuration)
    ///
    /// Example:
    /// ```
    /// fn on_plugin_init(mut payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
    ///     let config = payload.config()?;
    ///     // use config to initialize plugin...
    /// }
    /// ```
    pub fn config(&self) -> Result<TRouterPlugin::Config, Box<dyn Error>> {
        let sonic_value = sonic_rs::to_value(self.config)?;
        let config = sonic_rs::from_value(&sonic_value)?;
        Ok(config)
    }

    /// Registers a background task to be run by the router.
    /// The registered task struct should implement the `BackgroundTask` trait.
    /// The router starts the task only after `on_plugin_init` returns `Ok(Some(plugin))`.
    /// If the plugin disables itself or initialization fails, the router drops the task
    /// without starting it. A payload created with [`OnPluginInitPayload::new`] starts the
    /// task right away.
    ///
    /// [Refer to the docs for more details](https://the-guild.dev/graphql/hive/docs/router/extensibility/plugin_system#background-tasks)
    ///
    /// Example:
    /// ```
    /// struct MyBackgroundTask {
    ///     // fields for the task...
    /// }
    ///
    /// #[async_trait]
    /// impl BackgroundTask for MyBackgroundTask {
    ///     fn id(&self) -> &str {
    ///         "my_background_task"
    ///     }
    ///     async fn run(&self, token: CancellationToken) {
    ///         loop {
    ///           if token.is_cancelled() {
    ///             break;
    ///          }
    ///         // do background work...
    ///        }
    ///     }
    /// }
    ///
    /// impl RouterPlugin for MyPlugin {
    ///     // ...
    ///     fn on_plugin_init(mut payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
    ///         payload.register_background_task(MyBackgroundTask {
    ///             // initialize task fields...
    ///         });
    ///         // initialize plugin...
    ///     }
    /// }
    /// ```
    pub fn register_background_task<T>(&mut self, task: T)
    where
        T: BackgroundTask + 'static,
    {
        match &mut self.registrations {
            Registrations::Direct(manager) => manager.register_task(task),
            Registrations::Staged {
                background_tasks, ..
            } => background_tasks.push(Box::new(move |manager| manager.register_task(task))),
        }
    }
    /// Returning this will disable the plugin and it won't be initialized.
    /// This can be used if the plugin determines during initialization that it shouldn't run
    /// (e.g. due to missing configuration or environment variables).
    ///
    /// Example:
    /// ```
    /// fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult {
    ///     if some_condition {
    ///        return payload.disable_plugin();
    ///     }
    ///     // continue with initialization...
    /// }
    /// ```
    pub fn disable_plugin(&self) -> OnPluginInitResult<TRouterPlugin> {
        Ok(None)
    }
    /// Returning this will initialize the plugin with the provided instance.
    /// Example:
    /// ```
    /// fn on_plugin_init(mut payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
    ///     let config = payload.config()?;
    ///     let plugin_instance = Self {
    ///         // initialize plugin fields from config...
    ///     };
    ///     payload.initialize_plugin(plugin_instance)
    /// }
    /// ```
    pub fn initialize_plugin(&self, plugin: TRouterPlugin) -> OnPluginInitResult<TRouterPlugin> {
        Ok(Some(plugin))
    }
    /// If the plugin struct implements `Default`, this method can be used to initialize the plugin with default values.
    /// Example:
    /// ```
    /// #[derive(Default)]
    /// struct MyPlugin {
    ///   values: Vec<String>,
    /// }
    ///
    /// impl RouterPlugin for MyPlugin {
    ///     // ...
    ///     fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
    ///        payload.initialize_plugin_with_defaults()
    ///     }
    /// }
    /// ```
    pub fn initialize_plugin_with_defaults(&self) -> OnPluginInitResult<TRouterPlugin>
    where
        TRouterPlugin: Default,
    {
        Ok(Some(TRouterPlugin::default()))
    }
    /// Returning an error from this method will cause the router to fail initialization and the error will be logged.
    /// This can be used if the plugin encounters an unrecoverable error during initialization.
    /// Example:
    /// ```
    /// fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
    ///     if let Err(e) = do_some_initialization() {
    ///         return payload.error(e);
    ///     }
    ///     // continue with initialization...
    /// }
    /// ```
    pub fn error<TError>(err: TError) -> OnPluginInitResult<TRouterPlugin>
    where
        TError: Error + Into<BoxError>,
    {
        Err(err.into())
    }
}
