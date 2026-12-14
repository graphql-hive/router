---
hive-router: minor
---

# Build the router with `ring` in place of AWS-LC

The `hive-router` crate now has a feature for each crypto backend of rustls, named as rustls names them:

- `aws-lc-rs`: AWS-LC. It's on by default, so a build that doesn't touch the features is the one it was.
- `ring`: [`ring`](https://docs.rs/ring).

To build without AWS-LC, turn the default features off and `ring` on:

```toml
hive-router = { version = "0.3", default-features = false, features = ["ring"] }
```

That build has no `aws-lc-rs` and no `aws-lc-sys` in it.

The features decide which backends are compiled into the router, and which one `init_rustls_crypto_provider()` installs. The router's TLS (the subgraph and coprocessor clients, WebSocket connections to subgraphs, the OTLP and Zipkin exporters, S3 storage) keeps using the provider the process installed, whichever it is. Two things follow the feature itself: the signing of S3 requests, and the SHA-256 of persisted queries sent to subgraphs.

- With both features on, which happens when another crate of the application depends on `hive-router` with its defaults, AWS-LC is the one used.
- With neither, the crate doesn't compile, and says which features to pick from. `default-features = false` by itself built before, as the crate had no default features, and now needs one of the two next to it.

The router's binary and Docker image don't change: they're built with the default.
