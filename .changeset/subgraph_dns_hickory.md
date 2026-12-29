---
hive-router: patch
---

# Subgraph name lookups without a thread per connection

Subgraph hostnames are now resolved asynchronously with hickory instead of a blocking lookup per new connection. Bursts that open many subgraph connections at once no longer spawn a thread for each lookup, which lowers peak memory, tail latency and CPU usage under load. Answers are cached for their DNS TTL; `/etc/hosts` and `resolv.conf` are still honoured.
