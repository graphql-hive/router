---
hive-router: major
---

# `hive_router::graphql_tools` is gone

The router no longer re-exports `graphql-tools`. Plugins that push validation errors use the router's own types:

```diff
- use hive_router::graphql_tools::validation::utils::ValidationError;
+ use hive_router::ValidationError;
```

`ValidationError` keeps the same fields (`locations`, `message`, `error_code`), and `hive_router::Pos` replaces `graphql_tools::parser::Pos` in `locations`.
