---
hive-router: major
---

# Changes to the client `Cache-Control`

These apply with or without response caching, whenever a header rule propagates `cache-control` from subgraphs. The first one can make responses that were cached before uncacheable:

- A subgraph that returns data without `Cache-Control` now makes the client response `no-store, no-cache, must-revalidate`. Before, it only removed `public` and `immutable`. To keep caching such responses, set a `default` on the propagate rule, which fills in for each subgraph that sends no header, or add an `insert` rule with `algorithm: append` for that subgraph:

  ```yaml
  headers:
    all:
      response:
        - propagate:
            named: cache-control
            algorithm: append
            default: "public, max-age=60"
  ```

- An `insert` rule for `cache-control` now needs `algorithm: append`, and the router doesn't start without it. This includes a rule with no `algorithm`, which defaults to `last`. Before, the inserted value could replace a subgraph's `private` or `no-store`. Now it's merged with the subgraphs' values. To still pin a subgraph's value, don't propagate its `cache-control`.
- An unknown directive, like a vendor extension, is now skipped instead of turning the whole header into `no-store, no-cache`. A header with no directive the router knows still does.
- A directive sent more than once keeps its lowest value, and durations are read in the quoted form too, like `max-age="60"`.
