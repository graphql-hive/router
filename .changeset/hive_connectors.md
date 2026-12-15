---
hive-connectors: patch
hive-router: patch
node-addon: patch
---

Extract Apollo Connectors directive compilation and JSONSelection into `hive-connectors` so other Rust projects can use them without depending on the router.
