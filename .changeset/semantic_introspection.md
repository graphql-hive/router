---
hive-router: minor
---

# Semantic introspection (experimental)

The router can answer `__search` and `__definitions`, from the GraphQL AI working group's Semantic Introspection RFC, so agents can find what they need in a big schema without reading all of it.

```yaml
semantic_introspection:
  enabled: true
```

```graphql
{
  __search(query: "reviews of a product", first: 5) {
    coordinate # Product.reviews
    score # 0..1, the best match is 1
    pathsToRoot # [["Query.topProducts", "Product.reviews"]]
    cursor
    definition {
      ... on __Field { fieldName: name }
      ... on __Type { typeName: name kind }
    }
  }
  __definitions(coordinates: ["User", "Query.user(id:)"]) {
    ... on __Type { typeName: name }
    ... on __InputValue { inputName: name }
  }
}
```

- `__search(query, first = 10, after, minScore)` ranks types, fields, arguments, input fields, enum values and directives. Ranking is BM25F over names, parent types, return types and descriptions, with camelCase splitting, stemming, prefix and typo matching, a few synonyms, and a preference for fields close to the root, list fields for "list ..." and mutations for queries that start with an action verb. `first` is capped at 100.
- `__definitions(coordinates)` looks members up by schema coordinate. Coordinates that point at nothing are left out.
- The index is built when the supergraph loads, only when the feature is on. On a 28 MB schema: about 2 s to build, about 2 ms per search.
- Both are introspection fields: the `introspection` policy applies, and `limits.max_depth.ignore_introspection` covers them.
- Fields with the same name on different `__SchemaDefinition` members (`name` is `String!` on `__Field` and `String` on `__Type`) need aliases, as the GraphQL validation rules require.
