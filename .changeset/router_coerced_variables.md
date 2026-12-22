---
hive-router: major
---

# Plugins read variables from `CoercedVariables`

`variable_values` in `on_execute` and `coerced_variables()` in `on_graphql_analysis` give a `CoercedVariables` instead of an `Option<HashMap<String, Value>>`. It's empty when the operation has no variables with a value.

```diff
- payload.variable_values.as_ref().and_then(|variables| variables.get("id"))
+ payload.variable_values.get("id")
```

- `iter()`, `len()` and `is_empty()` work as on the map.
- It has no `Debug`, because the values are user data and shouldn't reach logs by accident. A plugin that used `{:?}` for a cache key should serialize it instead: `sonic_rs::to_string(payload.variable_values)`.

`coerced_variable(name)` and the operation views haven't changed.
