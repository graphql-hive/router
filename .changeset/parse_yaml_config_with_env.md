---
hive-router: minor
---

# Parse a config without the environment

`parse_yaml_config` applies the environment variable overrides (`PORT`, `LOG_LEVEL`, `HIVE_CDN_ENDPOINT` and the others) on top of the config it's given, as the router does for a config file. An application that embeds the router, or a test, may have those variables set for something else, and they changed the config it passed, or made it fail to parse.

The new `HiveRouterConfig::parse_yaml` takes a flag for the overrides, and one for the `from_env` placeholders a config has:

```rust
use hive_router::config::HiveRouterConfig;

// only what the YAML says, with its `from_env` placeholders resolved
let config = HiveRouterConfig::parse_yaml(yaml, false, true)?;
```

| `with_env_overrides` | `with_from_env` | The config is |
| --- | --- | --- |
| `true` | `true` | what `parse_yaml_config(yaml)` gives, whose behavior doesn't change |
| `false` | `true` | the YAML, with its `from_env` placeholders resolved |
| `false` | `false` | the YAML as it's written |

With the placeholders off, a plugin gets the placeholder in its config as it's written, and a field of the router's own that holds one fails to parse.
