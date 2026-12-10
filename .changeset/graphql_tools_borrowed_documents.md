---
graphql-tools: major
---

# A new graphql-tools: documents that borrow from their text

The crate is rewritten around the parser, schema reader and validator the Hive Router runs. The old parser, AST, visitors, printer and validation rules are gone. Stay on 0.5 if you need them.

- `lex`: the lexer.
- `doc`: operation documents. `doc::parse(text)` gives a `Doc` of flat tables (operations, fragments, selections, fields, arguments, directives, variables) whose names borrow from `text`. `doc::print` writes one back out.
- `sdl`: schema documents. `sdl::parse(text)` gives a `Document` of type, directive and schema definitions, borrowed the same way, with a printer (`Display`).
- `validation`: operation validation against a schema read from SDL, with the router's limits (depth, directives, aliases, `@defer` count).
- `unquote`: the string a string token stands for.
