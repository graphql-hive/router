---
hive-console-sdk: patch
hive-router: patch
---

# Usage reporting no longer holds up the request that fills the buffer

When the usage report buffer filled up, the request that filled it built the report and sent it to Hive itself, and its response only went out after that. With Hive healthy this added a round trip to one request in every `buffer_size`; while the usage endpoint hung, that request waited through timeouts and retries, about 20 seconds.

Full batches are now built and sent in the background, so no client request waits on Hive.
