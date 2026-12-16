---
hive-console-sdk: patch
hive-router: patch
---

# A CDN outage no longer looks like a missing persisted document

When the Hive CDN answered a persisted document request with any non-2xx status, 5xx included, the router treated it as "not found": the client got `PERSISTED_DOCUMENT_NOT_FOUND` and the ID went into the negative cache. The circuit breaker counted those answers as successes, so it never opened.

Now only a 404 means the document doesn't exist. Any other status is a failed fetch: the router tries the next endpoint, the ID is not negative-cached, and the failure counts against that endpoint's circuit breaker.
