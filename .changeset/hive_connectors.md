---
hive-connectors: patch
hive-router: patch
node-addon: patch
---

# `hive-connectors`

New crate with the Apollo Connectors building blocks shared by Hive Router and Hive federation composition: the `@source` and `@connect` declaration models, the JSONSelection mapping language and URL and header templates. It needs no GraphQL parser or HTTP client and supports Rust 1.87 and `wasm32-unknown-unknown`.
