# GraphQL parser parity reproductions

Checked on `kamil-fast-port` at `ebae9e27bb9ced7dd27fbcb2ad882a75db254b44`.
The reference was graphql-js 17.1.0.

## Whitespace and directive structure

`lib/graphql-tools/src/parser_whitespace_tests.rs` adds runnable Rust
reproductions for an operation and a representative SDL document. The test
generator inserts GraphQL ignored trivia at each lexer-token boundary, as well
as in one combined stress case. It covers spaces, tabs, LF/CR/CRLF, commas,
BOMs, and comments. The operation includes:

```graphql
field @include( if: # comment
  $c0)
... @skip ( if : $c0 ) { nested @include(if: $c0) }
```

The tests inspect the parsed directive nodes and their `if` arguments rather
than only checking parse success. `@skip` must be on the inline-fragment node;
the two `@include` directives must be on their respective field nodes. The SDL
test checks schema roots, type members, fields, nested types, defaults,
directive definitions, locations, and applied directives.

The equivalent operation and SDL documents, plus 364 and 1,615 trivia
variants respectively, were parsed with graphql-js. All variants retained the
same AST as their source document. The Rust parser tests pass for the same
corpus.

## Additional graphql-js parser-test parity gaps

These are outside the whitespace cases above. graphql-js's upstream
`src/language/__tests__/parser-test.ts` accepts the following documents; the
current `graphql-tools::doc::parse` rejects them:

1. Empty selection sets (upstream test: “allows parsing empty selection sets”):

   ```graphql
   { node { } }
   ```

2. Directives on variable definitions (upstream test: “parses variable
   definition with description, default value, and directives”):

   ```graphql
   query (
     "desc"
     $foo: Int = 42 @dir
   ) {
     field(foo: $foo)
   }
   ```

3. Operation descriptions (upstream test: “parses operation with description
   and variable descriptions”):

   ```graphql
   "Operation description"
   query myQuery($a: Int) { field(a: $a) }
   ```

These are recorded as parity reproductions only; no parser behavior is changed
here.
