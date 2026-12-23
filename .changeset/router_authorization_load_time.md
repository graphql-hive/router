---
hive-router: patch
---

# Large supergraphs with few or no authorization rules load faster

At load, the router works out which types lead to a field or type with `@authenticated`, `@requiresScopes` or `@policy`. It searched the schema again for every type, which took long when there was little or nothing to find: 3.7 seconds on a 30 MB supergraph with no rules at all. It now looks at every type once, which takes about 10 milliseconds there. What's allowed or denied hasn't changed.
