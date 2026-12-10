---
graphql-tools: patch
---

# Refactor GraphQL parser performance paths

Keep the hand-written recursive-descent query parser and byte-oriented tokenizer, while making
lookahead, checkpoint replay, token accounting, nesting limits, positions, and string escapes
explicit. The old query `combine` grammar is removed and its fixture coverage now exercises the
public parser.

Input ending exactly at the configured token limit is now accepted, so every operation needs one
token fewer than before. Strings, block strings and floats still don't count toward the limit.
Parse errors keep the same messages, and `\b` in a string now decodes to U+0008 instead of
U+0010. No public AST or function signatures change.
