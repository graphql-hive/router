---
hive-router: minor
---

# Adaptive concurrency limit for operations

The router now caps how many operations execute at once, and adjusts the cap to how long operations take to run. It's off by default; set `min` to turn it on:

```yaml
traffic_shaping:
  router:
    concurrency_limit:
      min: 64
      max: 1024
      queue:
        max_wait: 5s
        max_size: 10000
      reject_status: 503
```

- The limit starts at `min` and grows, up to `max` if set, while operations wait and their run time stays close to its usual level. When run time climbs past 5x that, it shrinks back toward `min`. When traffic drops, it drifts back toward `min`, but never below twice what's running. After 5 s without any operation it starts over at `min`.
- An operation over the limit waits in line. Leave `queue` out to wait until `request_timeout`, set `max_wait` / `max_size` to bound the line, or set `queue: false` to reject right away.
- A rejected operation gets `reject_status` (503 or 429), the `ROUTER_OVERLOADED` error code and a `Retry-After` header, set to about when the line will have drained.
