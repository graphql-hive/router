# hive-connectors

This crate provides the Apollo Connectors models and JSONSelection language shared by Hive Router and Hive federation composition.

`Source::compile` and `Connector::compile` take directive arguments as JSON objects and return typed declarations or a diagnostic with a validation code, message, and argument location when available. The `mapping` module parses and evaluates selections and URL and header templates.

The crate does not require a GraphQL parser or an HTTP client. It supports Rust 1.87 and `wasm32-unknown-unknown`.
