---
hive-router: minor
node-addon: patch
---

# Sign subgraph requests with AWS SigV4

The router can now sign the requests it sends to subgraphs with AWS Signature Version 4, for subgraphs behind AWS services that authorize callers with IAM, like Amazon VPC Lattice or Amazon API Gateway. It's off by default:

```yaml
traffic_shaping:
  all:
    aws_sigv4:
      region: eu-west-1
      service: vpc-lattice-svcs
      payload: unsigned
  subgraphs:
    public:
      aws_sigv4:
        enabled: false
    payments:
      aws_sigv4:
        region: us-east-1
        service: execute-api
        payload: signed
```

- `region`, `service` (the service's signing name) and `payload` are required. `payload: signed` puts the body's SHA-256 in the signature, as most services expect; `unsigned` sends `UNSIGNED-PAYLOAD`, as VPC Lattice requires, so `vpc-lattice-svcs` with `payload: signed` is rejected. Amazon S3 isn't supported.
- Signed requests are sent over HTTPS only. Set `allow_http: true` to sign `http://` URLs, for example for a VPC Lattice HTTP listener: over HTTP, the signature and the session token can be read on the network. The same goes for HTTPS with `tls.insecure_skip_ca_verification`, which stays allowed. Restrict `override_subgraph_urls` expressions to trusted destinations because the resolved endpoint receives the signature and any session token.
- A block under `subgraphs.<name>` replaces the one in `all` as a whole, and `enabled: false` turns signing off for that subgraph.
- Credentials come from the AWS default credential provider chain: environment variables, shared config and credentials files, web identity tokens (EKS IRSA), ECS and EKS Pod Identity container credentials, EC2 instance metadata. Profiles that use SSO or `credential_process` aren't supported. Providers that call AWS STS, like web identity, use the AWS SDK's default region chain (`AWS_REGION`, shared config, EC2 instance metadata). The configured `region` is used for signing subgraph requests. Set `AWS_EC2_METADATA_DISABLED=true` if the router doesn't use EC2 instance metadata. Credentials are loaded on the first signed request, building the chain again after each failed attempt until it finds some, then refreshed in the background up to 5 minutes before they expire, also without traffic. When a refresh fails, the previous credentials are used until they expire, and it's retried after 1 second, doubling up to 1 minute. Credentials without an expiry, like environment variables or a credentials file, are loaded once, so new ones need a restart. All subgraphs share them, also across supergraph reloads. Without `aws_sigv4`, nothing is loaded.
- Every HTTP request to the subgraph is signed: queries, mutations, entity fetches, `@defer`, both requests of an APQ fallback, and HTTP subscriptions (multipart, SSE and callback). The signature covers the request as it goes out, after compression and after every header the router sets.
- The signature replaces the `authorization` header, so an `authorization` header propagated from the client doesn't reach a subgraph that signs. Rename it with a header rule if the subgraph needs it. Headers are signed like the AWS SDKs sign them, except `traceparent`, `tracestate` and `x-forwarded-for`, which are sent unsigned since proxies can update them. A `host` header that names the URL's host and port is left to the transport, and a request with any other isn't sent.
- A request that can't be signed, for example because no credentials could be loaded, fails with `SUBGRAPH_AWS_SIGV4_FAILURE` and is never sent. Its message is the same whatever the cause, also with error masking off, and the router logs the cause. The circuit breaker ignores these failures, for queries and subscriptions alike, since the request didn't reach the subgraph.
- Waiting for credentials and signing count toward the subgraph's `request_timeout`. The wait happens before the request takes a slot under `max_connections_per_host`, so requests to subgraphs that don't sign never wait for AWS, and before an HTTP callback subscription is registered, so its heartbeat check can't expire it meanwhile.
- WebSocket requests can't be signed. A supergraph that sends WebSocket subscriptions to a subgraph that signs fails to load, rather than sending them unsigned.
