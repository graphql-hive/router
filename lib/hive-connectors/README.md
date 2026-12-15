# hive-connectors

This crate provides the Apollo Connectors models and JSONSelection language shared by Hive Router and Hive federation composition.

`Source::compile` and `Connector::compile` take directive arguments as JSON objects and return typed declarations or a diagnostic with a validation code, message, and argument location when available. The `mapping` module parses and evaluates selections and URL and header templates.

For composition, call `validate(&schema, directives.clone())` with the local `SubgraphSchema` and `validation::Directives` containing the original directive arguments in declaration order. The returned `ValidationResult` contains diagnostics and, unless there are errors, compiled sources and connectors in declaration order. Warnings do not prevent expansion.

After validation succeeds, call `validation::check_runtime(&schema, &directives)`. Each returned diagnostic prevents composition. Hive Router and Hive composition with Apollo Connectors support reject URLs that are not valid absolute HTTP(S) URLs after resolution or contain dot segments, reserved headers such as `accept-encoding`, `proxy-connection` and other hop-by-hop headers, a `batch.maxSize` that is not positive, and unknown sources even on requestless connectors. The router checks dynamic origins after rendering.

For `Expansion`, insert each source returned by `validate` into `schema.sources` by name and assign the connectors to `schema.connectors` in order, wrapping each model in `Arc`. Report expansion errors before composing the synthetic subgraphs.

The crate does not require a GraphQL parser or an HTTP client. It supports Rust 1.87 and `wasm32-unknown-unknown`.
