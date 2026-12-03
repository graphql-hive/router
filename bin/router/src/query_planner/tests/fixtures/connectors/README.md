# Composed connector fixtures

Regenerate from the repository root with Rover. Each config pins the composition version and uses the subgraph SDL next to it. Tests consume the checked-in supergraphs and do not need Rover.

```sh
for scenario in batch catalog inventory library namespaces nodes override reports runtime; do
  dir=bin/router/src/query_planner/tests/fixtures/connectors/$scenario
  rover supergraph compose --config "$dir/supergraph.yaml" --elv2-license accept > "$dir/supergraph.graphql"
done
```

- `batch`: a batch type connector using a composite representation with a nested key and a JSON request body.
- `catalog`: a list root, an `entity: true` lookup, a field connector using `$this`, repeatable type connectors with `$batch` and `$this`, and same-name sources in distinct graphs. Covers URL properties, error mappings, selection aliases, default arguments, headers, a form mutation, and text/empty responses. Uses connect v0.1 to v0.3 in the inputs; Rover normalizes v0.1 to v0.2 in the output.
- `inventory`: a GraphQL subgraph and a connector subgraph with a progressive override, nested requirements, type extensions, input objects and enums, and path-local field coverage.
- `library`: a GraphQL subgraph owns an entity interface, another subgraph extends it using `@interfaceObject` with both type and field connectors, and a third maps REST responses to a union and an interface. Also includes a mapping-only connector. Uses connect v0.4.
- `namespaces`: an unimported `@connect` under its default name and under an `as` alias. The default-name graph imports `@source` using an object with no `as`.
- `nodes`: an `entity: true` interface lookup reachable from a GraphQL subgraph, and an interface list connector whose mapping only produces common fields.
- `override`: a GraphQL document field whose progressive override label selects a REST connector.
- `reports`: source-only, connector-only, and combined error mappings. Includes overlapping source and connector headers with both `from` and `value`, `$config`, `$context`, `$request` and `$env`, endpoints for text and `+json` responses, and a non-connector cache tag.
- `runtime`: a v0.4 root list, absolute URL, virtual connector, and JSON and form mutations. The e2e harness replaces its upstream URL placeholder with a mock server address.

Scenarios are authored from Apollo's public documentation for [entities](https://www.apollographql.com/docs/graphos/connectors/entities), [batching](https://www.apollographql.com/docs/graphos/connectors/requests/batching), [URLs](https://www.apollographql.com/docs/graphos/connectors/requests/url), [bodies](https://www.apollographql.com/docs/graphos/connectors/requests/body), [headers](https://www.apollographql.com/docs/graphos/connectors/requests/headers), [responses](https://www.apollographql.com/docs/graphos/connectors/responses), [errors](https://www.apollographql.com/docs/graphos/connectors/responses/error-handling), [variables](https://www.apollographql.com/docs/graphos/connectors/mapping/variables), and [abstract types](https://www.apollographql.com/docs/graphos/connectors/mapping/abstract-types).
