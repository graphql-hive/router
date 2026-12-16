---
hive-router: major
---

# Plugins see subgraph responses with an empty body

When a subgraph answered with an empty body, the router failed the request before the `on_end` callbacks of `on_subgraph_http_request` ran. Plugins only saw a `SUBGRAPH_RESPONSE_BODY_EMPTY` error, without the HTTP status, so they couldn't tell an empty `400` from an empty `200` or `500`.

Now the body is checked after those callbacks, the same way the content-type and JSON checks already were. `on_end` gets the status, headers and the empty body of every response the subgraph sent, and a plugin can replace the response with `end_with_response`. When no plugin does, the request still fails with `SUBGRAPH_RESPONSE_BODY_EMPTY`.

If your plugin reads the body in `on_end`, it can now be empty.

Other effects:

- With request deduplication on, requests waiting on the same in-flight request now share its empty response. Before, each of them sent the request again, one after another.
- The HTTP client span of such a request no longer carries `error.type=SUBGRAPH_RESPONSE_BODY_EMPTY`. The error code is still on the subgraph operation span and on the `http.client.request.duration` metric.
- An empty body with a `Content-Encoding` header is no longer decompressed, so it fails with `SUBGRAPH_RESPONSE_BODY_EMPTY` instead of `SUBGRAPH_RESPONSE_DECOMPRESSION_FAILURE`.
- A response with an invalid content-type is now recorded on the HTTP client metrics, with `error.type=SUBREQUEST_MALFORMED_RESPONSE`. Before, it was left out.
