---
hive-router: major
---

# Rust API changes for response caching

Only code that uses the `hive-router` crate as a library (an embedded router or a plugin) is affected, and only when it builds these types itself. Reading them, and implementing plugin hooks, works as before.

- `RouterSharedState::new` takes the response cache as a new last argument, `Option<Arc<ResponseCache>>`. Pass `None` to run without it.
- New public fields, so struct literals of these types need them: `response_cache` on `FetchNode`, `BatchFetchNode`, `QueryPlannerOptions`, `QueryPlanExecutionOpts`, `Executor` and `Metrics`; `unbatched` on `EntityBatchAlias`; `subgraph_schema_hashes`, `cache_tag_formats` and `with_inaccessible` on `SchemaMetadata`; `cdn_tags` on `ExecutionContext`.
- New enum variants, so exhaustive matches need them: `PlanExecutionErrorKind::NotInResponseCache` and `RouterInitError::ResponseCacheError`.
- `ExecutionJob::Fetch`, `ExecutionJob::FlattenFetch` and `ExecutionJob::BatchFetch` have a new `cache` field, and `ExecutionJob::FlattenFetch` has `positions` in place of `context_group_offsets`.
- `ResponseCache` and `ResponseCacheError` are exported from the crate root. The rest of the response cache isn't public.
