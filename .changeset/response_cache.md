---
hive-router: minor
node-addon: patch
---

# Subgraph response caching

The router can now cache what subgraphs return, so the next request that needs the same data skips the subgraph. It's off by default:

```yaml
response_cache:
  enabled: true
  subgraphs:
    all:
      fallback_ttl: 60s
```

**What's cached**

- Root query fetches are cached as a whole, entity fetches per entity. When some entities of a fetch are cached, only the missing ones go to the subgraph.
- A response is stored only when its `Cache-Control` allows it, for its `s-maxage` or `max-age` minus its `Age`. `fallback_ttl` covers responses that opt in without a lifetime. Errors, non-2xx responses and `Vary` on headers outside `key_headers` aren't stored. Mutations and subscriptions don't use the cache.
- Keys cover the subgraph's schema and URL (after `override_subgraph_urls`), the subgraph operation, its variables, and the subgraph's `key_headers`: `[accept-language]` unless you set it. List every other header you propagate that changes what the subgraph returns, like a tenant id. A schema change only resets the keys of the subgraphs it touches. So does changing a subgraph's `scope`, `key_headers`, `cache_control.missing_scope`, `cache_control.missing_max_age` or enabled invalidation indexes (turning `invalidation` on or off included): the affected subgraphs start from an empty cache, so nothing stored under the old settings is served or missed by a purge. `fallback_ttl` changes keep the cache.
- `private` responses, and responses to requests with `Authorization`, `Proxy-Authorization`, `Cookie` or forwarded JWT claims, are stored per user under a `scope` expression, like `.request.jwt.claims.sub`, or not at all. A subgraph can still share a response to a request with credentials, with `public`, `s-maxage` or `must-revalidate` in its `Cache-Control`, or `scope: PUBLIC` in its hints. Responses with `Set-Cookie` are never stored. A request with credentials can still be served a shared entry stored from an anonymous one, so a subgraph that returns per-user data must say so, with `private`, `scope: PRIVATE`, or a `Vary: Authorization`, which isn't stored unless `Authorization` is in `key_headers`.
- Clients can send `Cache-Control: no-cache`, `no-store` or `only-if-cached`. `client_cache_control_header: false` ignores them.

**`@cacheControl`**

When the supergraph links `https://specs.graphql-hive.com/cache/v0.1`, the router reads each subgraph's `@cacheControl(maxAge:, scope:, inheritMaxAge:)` hints from `@join__directive(name: "hive__cacheControl")`, per type and field. Each hint applies only to fetches sent to the subgraph that wrote it, and subgraphs without any go by their `Cache-Control` header alone. A supergraph linking a version the router doesn't know is refused. Plain `@cacheControl` in the supergraph is ignored.

A hint alone is enough to cache. Next to a header, the lower lifetime wins, and the header's `no-store` still does. Each entity of a batch gets the lifetime of its own `__typename`. Clients never get a longer `max-age` than the hints or the subgraph's header give, and `maxAge: 0` sends them `no-store`. A `PRIVATE` or `maxAge: 0` hint reaches them when the subgraph sends no `Cache-Control` at all, so a `default` on the propagate rule never overrides it.

How long:

- A field's own `maxAge` wins, and without one it takes its return type's.
- An interface has its own `maxAge`, or else the lowest of the types implementing it in that subgraph. A union, which can't carry the directive, has the lowest of its members.
- A field selected on an interface counts for every type the object can be, each with its own field's hint, and the lowest wins.
- In an entity fetch, a type's `maxAge` is the default for its fields: a field's own can be shorter or longer, and the lowest of the selected ones wins. `@key` fields don't count, the entity is looked up by them. In a root fetch, a field can only lower the lifetime of the field above it, since that covers the list itself.
- With no `maxAge` on it or its type, a root field, or a field returning an object, interface or union, makes the fetch uncacheable, and so does an entity type. `inheritMaxAge: true` on the field or the type lets it take its parent's lifetime instead. Fields returning scalars always take their parent's.

That last rule is `cache_control.missing_max_age: zero`, the default. `unlimited`, per subgraph, makes a missing `maxAge` never limit anything, so the field above or the subgraph's `Cache-Control` header decides, for root fields and entity types too.

Who gets it:

- `scope: PRIVATE` acts like `private`. On a field, its type, or any type an interface or union can be, it always wins: `PUBLIC` elsewhere doesn't undo it.
- `scope: PUBLIC` shares data even when the request has credentials, as long as every hint the fetch reads says `PUBLIC` and the header isn't `private`. Check your existing `PUBLIC` hints before turning the cache on: they may have been written by habit.
- A hint without a `scope` is private when the request has credentials, unless the header allows sharing. That's `cache_control.missing_scope: private`, the default. `public`, per subgraph, reads it as `scope: PUBLIC`, like Apollo Server does. Use it only when all user data is marked `PRIVATE`. Data without any hint is never shared this way.

Hints on `@inaccessible` types and fields count too, since `@requires` and `@key` can fetch them.

**Storage**

- In memory (default, `max_size: 64MB`), or in Redis, standalone or cluster.
- A cache failure never fails a request. After 3 Redis failures in a row the cache pauses until Redis answers again.

**Invalidation**

An endpoint on its own address removes entries by subgraph, type, `@cacheTag` tag, entity key, or scope id. It's off by default and needs a `shared_key` of at least 32 characters. An entity key must hold one of the type's full `@key`s, nested fields included.

A `@cacheTag` value from a null or missing argument is written as nothing, so `p-{$args.id}` gives `p-`. Data whose `@cacheTag` can't be built isn't stored, even with tag invalidation and the CDN tag header off: once tag invalidation is turned on, an entry stored without its tags would still be served, and no purge by tag would reach it.

**Metrics**

Under `hive.router.response_cache`:

- `lookups_total` counts each root fetch or entity looked up: `hit`, `miss`, or `bypass` under the client's `no-cache`.
- `fetches_total` counts each subgraph fetch through the cache: `hit`, `partial_hit` when only some entities hit, `miss` or `bypass`.
- `writes_total` counts the entries of fetched responses: `stored`, or why they weren't, like `no_lifetime`, `no_store`, `private_without_scope`, `vary` or `too_large`.
- `store.duration` times store reads and writes, with `result` `ok` or `error`.
- `cdn.private_responses_total` counts responses made private for the CDN, by `response_cache.reason`.
- `invalidation.duration` and `invalidation.removed_entries_total` cover the invalidation endpoint.
- `paused` is `1` while a failing Redis has paused the cache. For the memory store, `memory.size` and `memory.evictions_total` show whether `max_size` is big enough.

Request metrics carry `supergraph.name` and `subgraph.name`. No label holds type names, tags or operations.

**Traces**

`response_cache.lookup` spans cover each fetch's cache read, with its result and hit count, and `response_cache.invalidation` spans cover the invalidation endpoint.

**Explain**

With `response_cache.allow_explain: true`, a request with the header `hive-explain-response-cache: true` gets `extensions.responseCache`, with an item for each root fetch, and for the entities of an entity fetch that have the same type and outcome:

```json
{
  "cacheControl": "private, max-age=300",
  "fetches": [
    {
      "subgraph": "products",
      "kind": "entity",
      "type": "Product",
      "fields": ["price"],
      "entities": 12,
      "cacheRead": "miss",
      "cacheWrite": "private_without_scope",
      "private": true,
      "key": { "variables": ["currency"], "headers": ["accept-language"] },
      "reasons": {
        "cacheWrite": "it's private, and the request has no `scope` id to keep it under",
        "private": "`scope: PRIVATE` on `Product.price`"
      }
    }
  ]
}
```

- `cacheControl` is what the client would get without asking. The explained response itself is `no-store`.
- `cacheRead` is `hit`, `miss`, or `skipped` when the client sent `no-cache` or the fetch doesn't use the cache.
- `cacheWrite` is `stored` when the entry was sent to the store, which doesn't mean Redis kept it, or why it wasn't. A hit has none.
- `ttl` is how many seconds the entry is kept, or has left on a hit. For several entities, it's the shortest.
- `key` names the variables and headers the entry depends on, to find out why a lookup misses. It never has their values.
- `reasons` says what decided the property of the same name: a hint, a header or a setting.

With `@defer`, only the fetches of the first part are there. It names types and fields that are `@inaccessible`, so it's off by default.

**CDN**

`cdn.vary` adds client headers to `Vary`, and `cdn.cache_tags` sends a cache tag header for the CDN `provider` picks (`cloudflare`, `fastly`, `akamai` or `custom`), to purge it by tag. Hits send the cache tags their entries were stored with, and a response whose CDN tags can't all go in the header, because a cache tag can't be built or a tag breaks the CDN's limits, goes out `private`, without it. `cache_status_header` adds the standard `Cache-Status` header (RFC 9211): `hive-router; hit`, `hive-router; fwd=uri-miss`, or `hive-router; fwd=uri-miss; detail=partial` when only some lookups hit.
