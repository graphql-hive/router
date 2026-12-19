---
hive-router: patch
---

# Start plugin background tasks only after the plugin initializes

A background task registered with `OnPluginInitPayload::register_background_task` used to start right away, even if the plugin then disabled itself or failed to initialize. The router now starts the task only when `on_plugin_init` returns `Ok(Some(plugin))`. Otherwise the task is dropped without running, also with `warn_on_error: true`. A payload created directly with `OnPluginInitPayload::new` still starts tasks right away.
