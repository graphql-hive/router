![Hive GraphQL Platform](https://the-guild.dev/graphql/hive/github-org-image.png)

# [`hive-router`](https://crates.io/crates/hive-router)

A fully open-source MIT-licensed GraphQL API router that can act as a [GraphQL federation](https://the-guild.dev/graphql/hive/federation) Router, built with Rust for maximum performance and robustness.

This crate helps you create a custom build of the Hive Router with your own plugins.

```rust
use hive_router::{
    configure_global_allocator, error::RouterInitError, init_rustls_crypto_provider, ntex,
    router_entrypoint, PluginRegistry, RouterGlobalAllocator,
};
use hive_router::plugins::hooks::on_plugin_init::{OnPluginInitPayload, OnPluginInitResult};
use hive_router::plugins::plugin_trait::RouterPlugin;
 
// Configure the global allocator required for Hive Router runtime
configure_global_allocator!();
 
// Declare and implement a simple plugin with no configuration and no extra hooks.
struct MyPlugin;
 
#[async_trait]
impl RouterPlugin for MyPlugin {
    // You can override this and add a custom config to your plugin
    type Config = ();
 
    fn plugin_name() -> &'static str {
        "my_plugin"
    }
 
    // `on_plugin_init` is required; other hooks are optional and go here.
    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin(Self)
    }
}
 
// This is the main entrypoint of the Router
#[hive_router::main]
async fn main() -> Result<(), RouterInitError> {
    // Configure Hive Router to use the OS's default certificate store
    init_rustls_crypto_provider();
 
    // Start and run the router entrypoint with your plugin
    router_entrypoint(
        PluginRegistry::new().register::<MyPlugin>(),
    )
    .await
}
```

## Crypto backend

The router's TLS is [rustls](https://docs.rs/rustls), and the crate has a feature for each of its crypto backends, named as rustls names them:

- `aws-lc-rs`, on by default: AWS-LC, which the router's binary and Docker image use.
- `ring`: [`ring`](https://docs.rs/ring). Without the default features, the build has no AWS-LC in it:

  ```toml
  hive-router = { version = "0.3", default-features = false, features = ["ring"] }
  ```

One of the two has to be on. `init_rustls_crypto_provider()` installs the one the crate is built with, and AWS-LC when it's built with both. An application can install another rustls provider instead, and the router's TLS uses it.

## VRL standard library

Expressions in the router's configuration can call `env` and the functions of the [VRL standard library](https://vrl.dev/functions). The standard library comes with the `vrl-stdlib` feature, on by default. Without it, expressions can still read values, compare them, branch with `if` and call `env`, and the build leaves out the standard library and its dependencies:

```toml
hive-router = { version = "0.6", default-features = false, features = ["aws-lc-rs"] }
```

An expression that calls a function of the standard library then fails to compile when the configuration is loaded, with `call to undefined function`.

- To learn more about the router itself, see the [router documentation](https://the-guild.dev/graphql/hive/docs/router).
- To learn how to extend the router, see the [extensibility guide](https://the-guild.dev/graphql/hive/docs/router/guides/extending-the-router).
- To learn more about the plugin system API, see the [API reference](https://the-guild.dev/graphql/hive/docs/router/plugin-system).
- If you don't need to extend the router, refer to the [getting started guide](https://the-guild.dev/graphql/hive/docs/router/getting-started).
