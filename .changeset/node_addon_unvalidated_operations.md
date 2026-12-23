---
node-addon: patch
---

# Operations nobody validated throw instead of ending the process

`plan` and `planAsync` take operations as they are, without validating them. Two kinds of invalid operations ended the Node process, which JavaScript can't catch. Now they throw an error:

- a fragment that spreads itself, directly or through other fragments, or fragments nested too deep
- `@include` or `@skip` with a variable the operation doesn't declare. Only some of these ended the process, the rest gave a plan. All of them throw now.
