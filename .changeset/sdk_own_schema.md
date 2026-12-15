---
hive-console-sdk: major
---

# The SDK reads documents with graphql-tools 0.6

The SDK no longer re-exports graphql-tools 0.5 or takes its schema document.

- `ExecutionReport.schema` is an `Arc<hive_console_sdk::schema::Schema>`. Build one from the supergraph's SDL with `Schema::new(sdl)`.
- `OperationProcessor::process` takes that `Schema`.
- Operations are normalized and their schema coordinates collected from the borrowed document, so the reported text and coordinates stay the same, and reading a big schema is about 3x faster.
