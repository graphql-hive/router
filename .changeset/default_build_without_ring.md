---
hive-router: minor
hive-console-sdk: minor
---

# The default build no longer compiles `ring`

A `hive-router` built with its default features (`aws-lc-rs`) still had [`ring`](https://docs.rs/ring) in it, next to AWS-LC. Three dependencies asked for it with a feature of their own. Now each build has one crypto backend: AWS-LC with the default features, `ring` with `default-features = false, features = ["ring"]`. A CI check covers both.

What changed to get there:

- **The router's HTTP clients** (Hive Console CDN and usage reporting, JWKS, Apollo GraphOS) took `reqwest` with a `ring` fallback, for a process with no rustls crypto provider installed. They now take it without a backend and use the installed provider, as the rest of the router's TLS does. The router's binary installs one at startup, and an embedded router already refuses to build without one. A custom binary has to call `init_rustls_crypto_provider()` (or install another provider) before `router_entrypoint`, as the plugin system's setup does. `router_entrypoint` now checks for it, and fails with the new `RouterInitError::NoCryptoProvider` when there's none. Before, a binary built with the default features started without one and panicked when it loaded its first supergraph: its rustls had two backends to pick from. A binary built with `ring` alone could run without the call, as rustls picks its only backend by itself. It gets the error now too, so add the call.
- **The OTLP gRPC exporter** took its TLS with `ring`. It now takes it without a backend.
- **Expressions lose three VRL functions**: `http_request`, `dns_lookup` and `reverse_dns`. VRL's network functions depend on a `reqwest` that compiles `ring` in, so they're turned off. An expression that calls one of them is now an invalid expression: the router logs VRL's `undefined function` diagnostic and refuses it, as it does for any expression that doesn't compile. The rest of the VRL standard library is unchanged.

## `hive-console-sdk`

The SDK has a new feature, `ring`, on by default. It keeps what the SDK did before: its HTTP clients fall back to `ring` when the process has installed no rustls crypto provider.

Without it, the SDK compiles no crypto backend, and the application has to install a provider before it creates a client (creating one panics otherwise):

```toml
hive-console-sdk = { version = "0.3", default-features = false }
```

The three VRL functions above are gone from the SDK's expressions too.
