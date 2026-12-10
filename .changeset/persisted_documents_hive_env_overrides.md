---
hive-router: patch
---

# Persisted documents in Hive take `HIVE_CDN_ENDPOINT` and `HIVE_CDN_KEY` with the other overrides

Persisted documents kept in Hive (`persisted_documents.storage.type: hive`) read `HIVE_CDN_ENDPOINT` and `HIVE_CDN_KEY` from the environment when the router started, whatever the config said about the environment. A config parsed without the environment variable overrides still got its endpoint and key replaced by them.

The two variables are now applied with the other overrides, when the config is loaded. A config file and `parse_yaml_config` get them as before, and they still win over `endpoint` and `key` in the config. A config parsed with the overrides off keeps its own.

A config that isn't loaded with `load_config` or parsed with one of the parse functions, such as one deserialized directly, doesn't get the two variables for persisted documents any more, as it never got the other overrides.
