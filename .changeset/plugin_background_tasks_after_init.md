---
hive-router: patch
---

# Start Background Tasks Only for Initialized Plugins

The router starts a plugin's background tasks only after the plugin initializes successfully. If the plugin disables itself or fails to initialize, its tasks do not run, even with `warn_on_error: true`.
