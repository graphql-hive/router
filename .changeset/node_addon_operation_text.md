---
node-addon: patch
---

# Fetch operations are the text the router sends

A fetch's `operation` is now exactly the text the router sends the subgraph: minified, with no space after `:` and `,`, fields in the planner's order (`__typename` isn't moved to the front anymore), and literal `@include(if: true)` / `@skip(if: false)` kept for the subgraph to apply. The plan's shape (requires, paths, rewrites, conditions) is unchanged.
