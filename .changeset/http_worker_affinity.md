---
hive-router: minor
---

# New `http.affinity` option to pin HTTP workers to CPUs

`http.affinity` (or the `ROUTER_HTTP_AFFINITY` environment variable) controls the CPU affinity of the HTTP server workers:

- `disabled` (default): workers are not pinned, the OS scheduler places them. This is the same behavior as before.
- `cpu`: each worker is pinned to one logical CPU.

```yaml
http:
  affinity: cpu
```

Use `cpu` for a router that has its own dedicated CPUs. Do not use it otherwise:

- The CPUs are chosen without regard to cgroup CPU quotas, such as Kubernetes' `resources.limits.cpu`.
- Several routers on one machine can pick the same cores.
- Blocking threads started by a worker inherit its CPU.

The option applies to the main HTTP server only. The workers of the subscription callback and Prometheus servers are never pinned.
