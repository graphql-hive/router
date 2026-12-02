## 0.5.15 (2026-12-02)

### Features

#### `@defer` validation rules

Two rules from graphql-js 17, for servers that support `@defer`. They aren't in the default rules, add them to a validation plan:

- `DeferDirectiveLabel`: a `label` has to be a static string, unique across every `@defer` in the document.
- `DeferDirectiveOnRootField`: no `@defer` on the root selection set of a mutation or subscription.

`@stream` isn't checked.

## 0.5.14 (2026-11-17)

### Features

#### Add `validation` configuration options to control input validation.

Input object variables containing unknown fields are rejected by default.

The new `validation.disable_unknown_input_fields_validation` option allows unknown fields in variables and forwards them to subgraphs unchanged. All other validation rules remain enforced, including required fields, type checks, and `@oneOf` constraints. Unknown fields are excluded from `@oneOf` field counting, and inline input values are still validated.

```yaml
validation:
  disable_unknown_input_fields_validation: true
```

The existing `ROUTER_DISABLE_INT_VALUE_RANGE_VALIDATION` environment variable also gains a configuration equivalent. The environment variable remains supported and takes precedence over the config file.

```yaml
validation:
  disable_int_value_range_validation: true
```

## 0.5.13 (2026-11-12)

### Fixes

#### Lists of different lengths are different values

`OverlappingFieldsCanBeMerged` treated a list argument and any prefix of it (`[]` included) as the same value, so `f(input: ["a"])` and `f(input: [])` could share a response key.

#### Object literals are checked outside input object positions

`ValuesOfCorrectType` only checked an object literal where an input object was expected, so `{ field(arg: { a: 1 }) }` passed validation even when `arg` is a `String`. An object literal anywhere else is now checked like any other value. Custom scalars still accept them.

## 0.5.12 (2026-11-02)

### Features

- Add validation options to control `Int` value range validation.

## 0.5.11 (2026-10-29)

### Features

#### Parse and format a schema one definition at a time

`parse_schema_definitions` parses a schema lazily, one definition per iteration, and `Definition::format_into` appends a definition to an existing buffer, the same way `Document::format` would print it. Together they let you process a huge schema without its whole AST in memory.

## 0.5.10 (2026-10-23)

### Features

#### Add `spanned_tokens` to split a document into tokens with their byte ranges

`graphql_tools::parser::spanned_tokens` returns every token of a GraphQL document with its kind (`TokenKind`) and the byte range it covers. A string or block string is a single token.

## 0.5.9 (2026-09-28)

### Features

#### Validate `@oneOf` literals and variables

Validation now enforces the GraphQL spec's rules for `@oneOf` input objects in operations:

- `ValuesOfCorrectType` rejects a `@oneOf` literal that doesn't set exactly one field (`OneOf Input Object "OneOfInput" must specify exactly one key.`), or sets it to `null` (`Field "OneOfInput.a" must be non-null.`). This covers arguments and variable default values.
- `VariablesInAllowedPosition` rejects a nullable variable used as the field of a `@oneOf` literal, such as `query ($a: String) { field(input: { a: $a }) }`, even when the variable has a default value (`Variable "$a" is of type "String" but must be non-nullable to be used for OneOf Input Object "OneOfInput".`).

#### Variable definitions can now have a description

As allowed by the September 2025 GraphQL spec (`query ("The user ID" $id: ID!) { ... }`)

### Fixes

#### Validate the range of `Int` literals

`ValuesOfCorrectType` validation rule now rejects `Int` literals outside the 32-bit range, for example `query ($v: Int = 2147483648)`, with `Int cannot represent non 32-bit signed integer value: 2147483648`.

#### Validate list literals in more positions

Validation now checks the items of a list literal whose type is a non-null list. For example, `query ($v: [Color]! = [PURPLE])` is rejected when `PURPLE` is not a `Color` value. Before, those items were not checked, so an invalid default was only caught when it was used, or was sent to the subgraph unchecked.

A list literal in a position that doesn't expect a list, like `query ($v: Color = [RED])` or `query ($v: Int = [1])`, is now rejected with a `ValuesOfCorrectType` error. Custom scalars still accept any literal, as described by the GraphQL specification.

## 0.5.8 (2026-07-26)

### Fixes

#### Support custom GraphQL root type names

Hive Router now reads `query`, `mutation`, and `subscription` root type names from the schema instead of assuming they are named `Query`, `Mutation`, and `Subscription`.

## 0.5.7 (2026-07-20)

### Fixes

#### Improve GraphQL operation validation

- **Faster validation (2-3x):** rules now share a single `OperationVisitor` pass over the operation document instead of each rule visiting it independently.
- **New `UniqueInputFieldNames` rule:** input object fields are now kept as a list rather than a map, so duplicate fields are no longer silently deduplicated before validation. A query like `{ field(input: { value: 1, value: 2 }) }` is now correctly rejected.
- **Fixed `VariablesInAllowedPosition`:** now accounts for default values on variables, field arguments, and input object fields. Nullable variables used in a non-null argument that defines a default are no longer incorrectly rejected.

## 0.5.6 (2026-06-30)

### Fixes

#### Fix: Traverse fragments linearly during cycle validation and inlining

GraphQL fragments can spread other fragments, e.g. `fragment A on T { ...B }`. When fragments form a long acyclic chain (A spreads B, B spreads C, and so on for thousands of links), we walked that chain with plain recursion. 

This change prevents the stack from being filled in such cases.

## 0.5.5 (2026-05-27)

### Fixes

#### Fix `VariablesInAllowedPosition` rejecting list-typed variables with a non-null default value

The router used to reject valid client queries that declared a list-typed variable with a non-null default value, for example:

```graphql
query Q($arg: [SomeEnum!] = SOME_VALUE) {
  field(arg: $arg)
}
```

with a `VariablesInAllowedPosition` validation error containing a malformed type:

```
Variable "$arg" of type "SomeEnum!!" used in position expecting type "[SomeEnum!]".
```

The rule used to compute the variable's effective type incorrectly when the variable was list-typed and had a non-null default value: it dropped the list wrapper and re-wrapped the inner element type in `NonNull`, producing the invalid `T!!` shape. Per [the spec](https://spec.graphql.org/draft/#sec-All-Variable-Usages-are-Allowed), a non-null default value makes the variable usable in a non-null position; the variable's effective type should be `NonNull(var_type)`, not `NonNull(element_type)`. So for `[SomeEnum!]` with a non-null default, the effective type is now correctly `[SomeEnum!]!` (and the query is accepted).

## 0.5.4 (2026-05-08)

### Fixes

#### Use Mutation and Subscription as default names for root types

`graphql-tools ` assumed the schema definition object provides them, but in case the schema definition object is not present, we use `Mutation` and `Subscription` as default names for root types.

## 0.5.3 (2026-03-16)

### Features

- Implements `AsRef` trait for `graphql_tools::parser::query::ast::TypeCondition`

## 0.5.2 (2026-03-05)

### Features

#### Plugin System

This release introduces a Plugin System that allows users to extend the functionality of Hive Router by creating custom plugins.

```rust
use hive_router::plugins::plugin_trait::RouterPlugin;
use hive_router::async_trait;
 
struct MyPlugin;
 
##[async_trait]
impl RouterPlugin for MyPlugin {
    type Config = ();
 
    fn plugin_name() -> &'static str {
        "my_plugin"
    }
}
```

You can learn more about the plugin system in the [technical documentation](https://the-guild.dev/graphql/hive/docs/router/plugin-system) and in [Extending the Router guide](https://the-guild.dev/graphql/hive/docs/router/guides/extending-the-router).

This new feature also exposes many of the Router's internals through the [`hive-router` crate](https://crates.io/crates/hive-router).

### Fixes

#### Internal GraphQL Validation Cache Key

- `ConsumerSchema` and `ValidationPlan` now implement `hash` property, which is calculated based on the SDL string of the consumer schema and the validation rules when the struct is created or when a new rule is added to the validation plan.
- Validation cache key is generated by hashing the SDL string of the consumer schema, and the validation rules together with the operation itself.
- All schema AST nodes now implement `Hash` trait, which allows us to hash the entire schema AST when generating the validation cache key.

## 0.5.1 (2026-02-06)

### Features

- Operation Complexity - Limit Aliases (#746)
- Operation Complexity - Limit Aliases (#749)

## 0.5.0 (2026-01-22)

### Breaking Changes

#### Refactor Parse Error Handling in `graphql-tools`

Breaking;
- `ParseError(String)` is now `ParseError(InternalError<'static>)`.
- - So that the internals of the error can be better structured and more informative, such as including line and column information.
- `ParseError`s are no longer prefixed with "query parse error: " in their Display implementation.

## 0.4.2 (2026-01-16)

### Fixes

#### Add `minify_query_document` for optimized query minification

Implements `minify_query_document` to minify parsed GraphQL operations directly, avoiding the need for an intermediate `Display` step. This new approach uses `itoa` and `ryu` for efficient integer and float formatting.

By minifying the query document representation instead of the query string, we achieve performance improvements: query minification time is reduced from 4μs to 500ns, and unnecessary allocations are eliminated.

Includes benchmarks and tests to validate the performance gains and correctness of the new implementation.

## 0.4.1 (2026-01-14)

### Fixes

#### Moves `graphql-tools` to router repository

This change moves the `graphql-tools` package to the Hive Router repository.

## Own GraphQL Parser

This change also introduces our own GraphQL parser (copy of `graphql_parser`), which is now used across all packages in the Hive Router monorepo. This allows us to have better control over parsing and potentially optimize it for our specific use cases.
