---
hive-router: minor
hive-console-sdk: minor
node-addon: patch
hive-apollo-router-plugin: patch
---

# Build the router without the VRL standard library

`hive-router` and `hive-console-sdk` have a `vrl-stdlib` feature that compiles in the functions of the [VRL standard library](https://vrl.dev/functions) for expressions. It's on by default, so a build that doesn't touch the features is the one it was.

Without it, expressions can call `env` and no other function, and the build leaves out the standard library and its dependencies (DNS lookups, grok, XML, CSV, the public suffix list, protobuf reflection, the crypto functions and others):

```toml
hive-router = { version = "0.6", default-features = false, features = ["aws-lc-rs"] }
```

An expression that calls a function of the standard library, `string!(...)` or `includes!(...)` for example, then fails to compile when the configuration is loaded, with `call to undefined function`.

- A build with `default-features = false` gets the standard library only with `vrl-stdlib` next to the crypto backend: `features = ["ring", "vrl-stdlib"]`.
- The `vrl` crate is no longer built with its default features, so its CLI and REPL dependencies (`rustyline`, `prettytable-rs`, `webbrowser`, ...) are gone from every build.

The router's binary and Docker image don't change: they're built with the default.
