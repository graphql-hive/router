---
hive-router: patch
node-addon: patch
---

# Update `jsonwebtoken` to 12

The JWT plugin uses `jsonwebtoken` 12, which brings these behaviors:

- Tokens with unknown `crit` header extensions are rejected.
- `sub`, `iss` and `aud` claims are type checked more strictly.

Projects that embed the router and use `jsonwebtoken` themselves should use version 12 too, to avoid ending up with two copies of it and its crypto dependencies.
