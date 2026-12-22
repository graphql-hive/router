---
hive-router: patch
---

# The query string is no longer logged

The debug log line "http request started" had a `query_string` field. For GET requests it held the operation's variables with their values, so the field is gone. The method and path are still logged.
