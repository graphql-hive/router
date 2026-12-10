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

The router doesn't depend on graphql-tools 0.5 anymore:

- `query_planner` AST types can no longer be built `From` graphql-tools parser types. `query_planner::ast::from_doc` builds them from a parsed `graphql_tools::doc::Doc`.
- `query_planner::utils::parsing::parse_operation` checks the text parses and returns it; `safe_parse_operation` and friends are gone.
- `executor::variables::ValidationOptions` is the router's own, same fields.
- The graphql-tools based limit rules in `pipeline::validation` (`max_depth_rule` and the rest) and `pipeline::validation::fast::to_graphql_tools` are gone, the router's validator runs those checks.
