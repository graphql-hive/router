---
hive-router: patch
---

# `insta` is a dev-dependency only

`insta` was listed under both `[dependencies]` and `[dev-dependencies]` of `hive-router`, but only tests use it. It is now a dev-dependency only, so projects that depend on the `hive-router` crate no longer compile `insta` and its dependencies.
