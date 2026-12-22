---
hive-router: patch
---

# The `http.server` span no longer has the query string

`url.full` (and its deprecated name `http.url`) on the `http.server` span held the whole URL. For GET requests that included the operation's variables with their values. The attribute now ends before the `?`. Spans of requests to subgraphs are unchanged.
