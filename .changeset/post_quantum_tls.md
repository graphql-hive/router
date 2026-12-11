---
hive-router: patch
node-addon: patch
---

# Prefer post-quantum key exchange in TLS

The router now offers and picks the hybrid `X25519MLKEM768` key exchange first, for both incoming HTTPS connections and outgoing ones (subgraphs, websockets, coprocessor, telemetry, Hive Console).

Peers that don't support it fall back to `X25519`, `secp256r1` or `secp384r1` like before, so nothing needs to change in the config.
