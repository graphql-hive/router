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
- Keys cover the subgraph's schema and URL (after `override_subgraph_urls`), the subgraph operation, its variables, the subgraph's `key_headers` and forwarded client `extensions`. A schema change only resets the keys of the subgraphs it touches.
- `private` responses, and responses to requests with `Authorization`, `Proxy-Authorization`, `Cookie` or forwarded JWT claims, are stored per user under a `scope` expression, like `.request.jwt.claims.sub`, or not at all. Responses with `Set-Cookie` are never stored.
- Clients can send `Cache-Control: no-cache`, `no-store` or `only-if-cached`. `client_cache_control: false` ignores them.

**`@cacheControl`**

When the supergraph links `https://specs.graphql-hive.com/cache/v0.1`, the router reads each subgraph's `@cacheControl(maxAge:, scope:, inheritMaxAge:)` hints from `@join__directive(name: "hive__cacheControl")`, per type and field. Each hint applies only to fetches sent to the subgraph that wrote it, and subgraphs without any go by their `Cache-Control` header alone. A supergraph linking a version the router doesn't know is refused. Plain `@cacheControl` in the supergraph is ignored.

Each entity of a batch gets the lifetime of its own `__typename`, the lower of it and the header's. A hint alone is enough to cache, `scope: PRIVATE` acts like `private`, and the header's `no-store` still wins.

A field's own `maxAge` wins over its return type's, and without one it takes the type's. `PRIVATE` on either the field or its type makes it private. A root field, or a field returning an object, interface or union, with no `maxAge` on it or its type makes the fetch uncacheable, and so does an entity type with no `maxAge`. `inheritMaxAge: true` on the field or the type lets it take its parent's lifetime instead. Fields returning scalars always take their parent's. A union, which can't carry the directive, takes its members' hints in that subgraph: the lowest `maxAge` when each has one, private when any is. That's `cache_control.missing_max_age: zero`, the default. `unlimited`, per subgraph, makes a missing `maxAge` never limit anything, so the field above or the subgraph's `Cache-Control` header decides, for root fields and entity types too.

**Storage**

- In memory (default, `max_size: 64MB`), or in Redis, standalone or cluster.
- A cache failure never fails a request. After 3 Redis failures in a row the cache pauses until Redis answers again.

**Invalidation**

An endpoint on its own address removes entries by subgraph, type, `@cacheTag` tag, entity key, or scope id. It's off by default and needs a `shared_key` of at least 32 characters. An entity key must hold one of the type's full `@key`s.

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

**CDN**

`cdn.vary` adds client headers to `Vary`, and `cdn.cache_tags` sends a cache tag header for Cloudflare, Fastly, Akamai or a custom CDN, to purge it by tag. Hits send the cache tags their entries were stored with, and a response whose labels can't all go in the header, because a cache tag can't be built or a label breaks the CDN's limits, goes out `private`, without it. `debug_header` adds the standard `Cache-Status` header (RFC 9211): `hive-router; hit`, `hive-router; fwd=uri-miss`, or `hive-router; fwd=uri-miss; detail=partial` when only some lookups hit.

# Changes to the client `Cache-Control`

These apply with or without response caching, whenever a header rule propagates `cache-control` from subgraphs:

- A subgraph that returns data without `Cache-Control` now makes the client response `no-store, no-cache, must-revalidate`. Before, it only removed `public` and `immutable`. To keep caching such responses, set a `default` on the propagate rule, which fills in for each subgraph that sends no header, or add an `insert` rule for that subgraph:

  ```yaml
  headers:
    all:
      response:
        - propagate:
            named: cache-control
            algorithm: append
            default: "public, max-age=60"
  ```
- An unknown directive, like a vendor extension, is now skipped instead of turning the whole header into `no-store, no-cache`. A header with no directive the router knows still does.
- A directive sent more than once keeps its lowest value, and durations are read in the quoted form too, like `max-age="60"`.
