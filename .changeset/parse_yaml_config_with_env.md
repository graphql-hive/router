---
hive-router: minor
---

# Parse a config without the environment variable overrides

`parse_yaml_config` applies the environment variable overrides (`PORT`, `LOG_LEVEL`, `HIVE_CDN_ENDPOINT` and the others) on top of the config it's given, as the router does for a config file. An application that embeds the router, or a test, may have those variables set for something else, and they changed the config it passed, or made it fail to parse.

The new `parse_yaml_config_with_env` takes a flag for it:

```rust
use hive_router::config::parse_yaml_config_with_env;

// only what the YAML says
let config = parse_yaml_config_with_env(yaml, false)?;
```

`parse_yaml_config(yaml)` is `parse_yaml_config_with_env(yaml, true)`, so its behavior doesn't change. The `from_env` placeholders a config has are resolved either way, because they're part of the config.
