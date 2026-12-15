# Connector supergraphs

Each `supergraph.yaml` lists the subgraphs for Rover 2.14.1 (`supergraph.graphql`) and Hive (`supergraph.hive.graphql`). To regenerate the Hive files, run this from the router root with a checkout of [federation-composition-rs](https://github.com/graphql-hive/federation-composition-rs) that supports connectors (revision `e7049fc`):

```sh
HIVE_COMPOSITION=/path/to/federation-composition-rs bin/router/src/query_planner/tests/fixtures/connectors/compose-hive.sh
```

The script builds a temporary Rust program outside the router workspace. It applies the same federation link versions as Hive's connector tests in memory, without editing the subgraphs:

- `inventory`, `library`, `nodes`, `override` and `runtime` use v2.13, the highest version Hive supports. They need no v2.14 features.
- `nested-key` uses v2.11, the minimum for Connect v0.2. Rover upgrades the v2.10 link implicitly.

Two fixtures have only Rover output. Hive rejects `inventory` because `compareStock.late.color` cannot be resolved and the `color` requirement for `Stock.visible` cannot be met through `compareStock.early`, `compareStock.late` or `stock`. Hive rejects `reports` because `@cacheTag` is unsupported.
