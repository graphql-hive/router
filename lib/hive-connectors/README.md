# hive-connectors

This crate provides the Apollo Connectors models and JSONSelection language shared by Hive Router and Hive federation composition.

`Source::compile` and `Connector::compile` take directive arguments as JSON objects and return typed declarations or a diagnostic with a validation code, message, and argument location when available. The `mapping` module parses and evaluates selections and URL and header templates.

For composition, call `validate(&schema, directives)` with the local `SubgraphSchema` and `validation::Directives` containing the original directive arguments in declaration order. The returned `ValidationResult` contains diagnostics and, unless there are errors, compiled sources and connectors in declaration order. Warnings do not prevent expansion.

For `Expansion`, insert each returned source into `schema.sources` by name and assign the connectors to `schema.connectors` in order, wrapping each model in `Arc`. Do not recompile them. The router uses `Source::compile` and `Connector::compile` without running composition validation and enforces stricter URL and batch size rules.

The crate does not require a GraphQL parser or an HTTP client. It supports Rust 1.87 and `wasm32-unknown-unknown`.
