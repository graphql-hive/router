# graphql-tools out of schema loading (plan, 2026-12-10)

Today one `parse_schema` (query_planner/utils/parsing.rs) makes a graphql-tools schema Document, and
`Supergraph::from_document` builds everything from it: SupergraphState + federation_spec parsers,
ConsumerSchema (strip internals, prune @inaccessible, add introspection types + @defer), the
introspection SchemaMetadata, the validator's Schema, PublicSchema, and the fast planner (from a
re-print of the document; it has its own lexer). Plugins see the Document in several public places.

## Stages
1. Schema document of our own: parse SDL with the planner's lexer into an owned model (types,
   fields, args, input fields, enum values, directives with their arguments, descriptions, default
   values as text, schema/extension definitions) + printer. Differential test against graphql-tools
   over the fixtures and hive-corpus supergraphs (parse -> print -> same).
2. Consumer schema on it: strip internals, prune @inaccessible, introspection types, @defer.
3. Readers move over, one commit each: validator Schema::new, introspection (SchemaMetadata +
   resolver, the 720-line rewrite), SupergraphState + federation_spec (auth groups read straight
   from directive args, the AST Value goes), entity keys, schema_filter, fast planner (no re-print).
4. Public API: PublicSchema.document, SupergraphData.supergraph_schema, on_supergraph_reload
   `new_ast`, ConsumerSchema.document, SupergraphBuildError::ParseError, SchemaView internals,
   `pub use graphql_tools` -> our types. Breaking for plugins.
5. Usage reporting: hive-console-sdk takes a graphql-tools schema Document per report (published
   crate, also normalizes/minifies operations with graphql-tools).

Left on graphql-tools after this: ValidationError/Pos as the public error type, ValidationOptions,
the validate_diff reference rules, anonymize CLI, hive-console-sdk (stage 5 decides).
