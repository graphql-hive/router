//! Turning GraphQL operations into MCP tools: reading the sources, validating against the
//! supergraph, and building each tool's schemas and metadata.

use std::{
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    path::Path,
    sync::Arc,
};

use futures::{StreamExt, TryStreamExt};
use graphql_tools::{
    parser::parse_query,
    static_graphql::{query, schema},
    validation::{utils::ValidationError, validate::validate, validate::ValidationPlan},
};
use hive_console_sdk::{
    expressions::lib::CompileExpression, persisted_documents::PersistedDocumentsManager,
};
use serde_json::{json, Map, Value};
use tracing::{error, warn};
use xxhash_rust::xxh3::Xxh3;

use crate::{
    config::mcp::{McpHiveSource, McpOperationsSource},
    mcp::{
        front_matter::{self, Annotations, OperationMeta, VariableMeta},
        json_schema::{self, InputProperty, TypeMap},
    },
    pipeline::persisted_documents::resolve::shared_file_manifest::{parse_manifest, DocumentsById},
    vrl::expressions::VrlProgram,
};

const LOG_TARGET: &str = "hive_router::mcp";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Query,
    Mutation,
}

pub struct Tool {
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub operation_name: String,
    /// `Query` or `Mutation` type name, where the operation starts.
    pub root_type: String,
    /// The operation plus the fragments it uses, without descriptions.
    pub document: String,
    pub input_schema: Value,
    /// Only when the result (after `output_path`) is an object, MCP wants objects there.
    pub output_schema: Option<Value>,
    pub output_path: Vec<String>,
    pub annotations: Value,
    pub meta: Option<Map<String, Value>>,
    /// Variables the router fills in, never the agent.
    pub injects: Vec<(String, Arc<VrlProgram>)>,
}

impl Tool {
    /// The tool as `tools/list` shows it.
    pub fn to_json(&self) -> Value {
        let mut tool = json!({
            "name": self.name,
            "inputSchema": self.input_schema,
            "annotations": self.annotations,
        });
        if let Some(title) = &self.title {
            tool["title"] = title.clone().into();
        }
        if let Some(description) = &self.description {
            tool["description"] = description.clone().into();
        }
        if let Some(output_schema) = &self.output_schema {
            tool["outputSchema"] = output_schema.clone();
        }
        if let Some(meta) = &self.meta {
            tool["_meta"] = meta.clone().into();
        }
        tool
    }
}

#[derive(Default)]
pub struct ToolSet {
    tools: Vec<Arc<Tool>>,
}

impl ToolSet {
    pub fn tools(&self) -> &[Arc<Tool>] {
        &self.tools
    }

    pub fn get(&self, name: &str) -> Option<&Arc<Tool>> {
        self.tools.iter().find(|t| t.name == name)
    }
}

/// One GraphQL document read from a source.
#[derive(Clone, PartialEq)]
pub struct SourceDocument {
    /// Where it came from, for logs: a file path, or `manifest.json#<id>`.
    pub origin: String,
    pub text: Arc<str>,
}

/// A source as last read, plus the last version that built fine (manifests fall back to it).
pub struct LoadedSource {
    pub config: McpOperationsSource,
    /// The CDN client of a `hive` source.
    pub cdn: Option<PersistedDocumentsManager>,
    pub hash: u64,
    pub current: Arc<Vec<SourceDocument>>,
    pub last_good: Option<Arc<Vec<SourceDocument>>>,
}

impl LoadedSource {
    fn strict(&self) -> bool {
        !matches!(self.config, McpOperationsSource::Directory(_))
    }

    pub async fn read(&self) -> Result<Vec<SourceDocument>, String> {
        match (&self.config, &self.cdn) {
            (McpOperationsSource::Directory(path), _) => {
                read_directory(Path::new(&path.absolute)).await
            }
            (McpOperationsSource::Manifest(path), _) => read_manifest(&path.absolute).await,
            (McpOperationsSource::Hive(hive), Some(cdn)) => read_hive(hive, cdn).await,
            (McpOperationsSource::Hive(_), None) => Err("hive source has no CDN client".into()),
        }
    }
}

async fn read_directory(root: &Path) -> Result<Vec<SourceDocument>, String> {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let mut entries = tokio::fs::read_dir(&dir)
            .await
            .map_err(|err| format!("can't read directory {}: {err}", dir.display()))?;
        // an error mid-listing fails the read, a partial list would drop tools
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|err| format!("can't read directory {}: {err}", dir.display()))?
        {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if is_graphql_file(&path) {
                files.push(path);
            }
        }
    }
    // same order on every read, so the hash only changes when the content does
    files.sort();

    let mut documents = Vec::with_capacity(files.len());
    for path in files {
        let text = tokio::fs::read_to_string(&path)
            .await
            .map_err(|err| format!("can't read {}: {err}", path.display()))?;
        documents.push(SourceDocument {
            origin: path.display().to_string(),
            text: text.into(),
        });
    }
    Ok(documents)
}

fn is_graphql_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("graphql" | "gql")
    )
}

async fn read_manifest(path: &str) -> Result<Vec<SourceDocument>, String> {
    let raw = tokio::fs::read(path)
        .await
        .map_err(|err| format!("can't read manifest {path}: {err}"))?;
    let manifest = parse_manifest(path, &raw).map_err(|err| err.to_string())?;
    let documents = DocumentsById::try_from(manifest).map_err(|err| err.to_string())?;
    let mut documents: Vec<_> = documents
        .iter()
        .map(|(id, text)| SourceDocument {
            origin: format!("{path}#{id}"),
            text: text.clone(),
        })
        .collect();
    documents.sort_by(|a, b| a.origin.cmp(&b.origin));
    Ok(documents)
}

/// The app deployment manifest Console puts on the CDN at `apps/<app>/<version>`.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct HiveManifest {
    is_active: bool,
    document_hashes: Vec<String>,
}

async fn read_hive(
    source: &McpHiveSource,
    cdn: &PersistedDocumentsManager,
) -> Result<Vec<SourceDocument>, String> {
    let app = format!("{}~{}", source.app, source.version);
    // the manifest flips to inactive when the version is retired, so it's never cached
    let raw = cdn
        .fetch_uncached(&app)
        .await
        .map_err(|err| format!("can't fetch the manifest of app deployment {app}: {err}"))?;
    let manifest: HiveManifest = serde_json::from_str(&raw)
        .map_err(|err| format!("can't parse the manifest of app deployment {app}: {err}"))?;
    if !manifest.is_active {
        warn!(target: LOG_TARGET, app, "app deployment is retired, none of its tools are served");
        return Ok(Vec::new());
    }

    // documents never change for a hash, the CDN client caches them
    let mut documents: Vec<SourceDocument> =
        futures::stream::iter(manifest.document_hashes.into_iter().map(|hash| {
            let id = format!("{app}~{hash}");
            async move {
                match cdn.resolve_document(&id).await {
                    Ok(text) => Ok(SourceDocument {
                        origin: id,
                        text: text.into(),
                    }),
                    Err(err) => Err(format!("can't fetch document {id}: {err}")),
                }
            }
        }))
        .buffer_unordered(16)
        .try_collect()
        .await?;
    documents.sort_by(|a, b| a.origin.cmp(&b.origin));
    Ok(documents)
}

pub fn hash_documents(documents: &[SourceDocument]) -> u64 {
    let mut hasher = Xxh3::new();
    for d in documents {
        d.origin.hash(&mut hasher);
        d.text.hash(&mut hasher);
    }
    hasher.finish()
}

pub struct BuildContext<'a> {
    pub schema: &'a schema::Document,
    pub types: TypeMap<'a>,
    pub validation_plan: &'a ValidationPlan,
}

/// Builds every source's tools. A directory skips what's broken, a manifest is all or
/// nothing (manifest, hive) and falls back to its last good version.
pub fn build_tool_set(ctx: &BuildContext, sources: &mut [LoadedSource]) -> ToolSet {
    let mut tools: Vec<Arc<Tool>> = Vec::new();
    let mut names = HashSet::new();

    for source in sources.iter_mut() {
        let built = build_source(ctx, source);
        for tool in built {
            if !names.insert(tool.name.clone()) {
                error!(target: LOG_TARGET, tool = tool.name, "two operations make a tool with the same name, keeping the first one");
                continue;
            }
            tools.push(Arc::new(tool));
        }
    }

    tools.sort_by(|a, b| a.name.cmp(&b.name));
    ToolSet { tools }
}

fn build_source(ctx: &BuildContext, source: &mut LoadedSource) -> Vec<Tool> {
    if !source.strict() {
        let (tools, errors) = build_documents(ctx, &source.current);
        for err in errors {
            error!(target: LOG_TARGET, "{err}, skipping it");
        }
        return tools;
    }

    let (tools, errors) = build_documents(ctx, &source.current);
    if errors.is_empty() {
        source.last_good = Some(source.current.clone());
        return tools;
    }
    for err in &errors {
        error!(target: LOG_TARGET, "{err}");
    }

    let fallback = source
        .last_good
        .clone()
        .filter(|last_good| !Arc::ptr_eq(last_good, &source.current));
    let Some(last_good) = fallback else {
        error!(target: LOG_TARGET, "manifest has errors, none of its tools are served");
        return Vec::new();
    };
    let (tools, errors) = build_documents(ctx, &last_good);
    if errors.is_empty() {
        warn!(target: LOG_TARGET, "manifest has errors, serving its last good version");
        return tools;
    }
    error!(target: LOG_TARGET, "manifest has errors and its last good version doesn't work with the current schema either, none of its tools are served");
    Vec::new()
}

/// Every operation of every document, as a tool or an error.
pub fn build_documents(
    ctx: &BuildContext,
    documents: &[SourceDocument],
) -> (Vec<Tool>, Vec<String>) {
    let mut tools = Vec::new();
    let mut errors = Vec::new();

    for document in documents {
        let parsed = match parse_query::<String>(&document.text) {
            Ok(parsed) => parsed.into_static(),
            Err(err) => {
                errors.push(format!("{}: {err}", document.origin));
                continue;
            }
        };
        let fragments: HashMap<&str, &query::FragmentDefinition> = parsed
            .definitions
            .iter()
            .filter_map(|d| match d {
                query::Definition::Fragment(f) => Some((f.name.as_str(), f)),
                _ => None,
            })
            .collect();

        for definition in &parsed.definitions {
            let query::Definition::Operation(operation) = definition else {
                continue;
            };
            match build_tool(ctx, operation, &fragments) {
                Ok(tool) => tools.push(tool),
                Err(err) => errors.push(format!("{}: {err}", document.origin)),
            }
        }
    }

    (tools, errors)
}

struct OperationParts<'a> {
    name: &'a str,
    kind: ToolKind,
    variables: &'a [query::VariableDefinition],
    selection_set: &'a query::SelectionSet,
}

fn operation_parts(operation: &query::OperationDefinition) -> Result<OperationParts<'_>, String> {
    let (name, kind, variables, selection_set) = match operation {
        query::OperationDefinition::Query(q) => (
            &q.name,
            ToolKind::Query,
            &q.variable_definitions,
            &q.selection_set,
        ),
        query::OperationDefinition::Mutation(m) => (
            &m.name,
            ToolKind::Mutation,
            &m.variable_definitions,
            &m.selection_set,
        ),
        query::OperationDefinition::Subscription(s) => {
            let name = s.name.as_deref().unwrap_or("anonymous");
            return Err(format!("subscription {name} can't be a tool"));
        }
        query::OperationDefinition::SelectionSet(_) => {
            return Err("an anonymous operation can't be a tool, give it a name".to_string());
        }
    };
    let Some(name) = name else {
        return Err("an anonymous operation can't be a tool, give it a name".to_string());
    };
    Ok(OperationParts {
        name,
        kind,
        variables,
        selection_set,
    })
}

fn build_tool(
    ctx: &BuildContext,
    operation: &query::OperationDefinition,
    fragments: &HashMap<&str, &query::FragmentDefinition>,
) -> Result<Tool, String> {
    let parts = operation_parts(operation)?;
    let op_name = parts.name;
    let at = |err: String| format!("operation {op_name}: {err}");

    let described = front_matter::parse::<OperationMeta>(operation.description()).map_err(at)?;
    let meta = described.meta;

    let document = standalone_document(operation, fragments);
    let validation_errors = validate(ctx.schema, &document, ctx.validation_plan);
    if !validation_errors.is_empty() {
        return Err(at(join_validation_errors(&validation_errors)));
    }

    let name = meta.name.clone().unwrap_or_else(|| snake_case(op_name));
    check_tool_name(&name).map_err(at)?;

    let mut properties = Vec::new();
    let mut injects = Vec::new();
    for variable in parts.variables {
        let described = front_matter::parse::<VariableMeta>(variable.description.as_deref())
            .map_err(|err| at(format!("variable ${}: {err}", variable.name)))?;
        if let Some(expression) = &described.meta.inject {
            let program = expression.compile_expression(None).map_err(|err| {
                at(format!(
                    "variable ${}: invalid inject expression: {err}",
                    variable.name
                ))
            })?;
            injects.push((variable.name.clone(), Arc::new(program)));
            continue;
        }
        properties.push(InputProperty {
            name: &variable.name,
            var_type: &variable.var_type,
            default_value: variable.default_value.as_ref(),
            description: described.prose,
            examples: described.meta.examples,
        });
    }
    let input_schema = json_schema::input_schema(&ctx.types, &properties);

    let root_type = match parts.kind {
        ToolKind::Query => ctx.schema.query_type().name.as_str(),
        ToolKind::Mutation => ctx
            .schema
            .mutation_type()
            .map(|m| m.name.as_str())
            .unwrap_or("Mutation"),
    };
    let output_path: Vec<String> = meta
        .output_path
        .as_deref()
        .map(|p| p.split('.').map(str::to_string).collect())
        .unwrap_or_default();
    let full_output =
        json_schema::output_schema(&ctx.types, root_type, parts.selection_set, fragments);
    let narrowed = narrow(&full_output, &output_path).ok_or_else(|| {
        at(format!(
            "output_path '{}' doesn't match the selection (only object fields can be walked)",
            output_path.join(".")
        ))
    })?;
    let output_schema = (meta.output_schema != Some(false))
        .then(|| as_object_schema(narrowed))
        .flatten();

    let description = described
        .prose
        .or_else(|| single_root_field_description(ctx, root_type, parts.selection_set));

    Ok(Tool {
        name,
        title: Some(meta.title.unwrap_or_else(|| op_name.to_string())),
        description,
        operation_name: op_name.to_string(),
        root_type: root_type.to_string(),
        document: document.to_string(),
        input_schema,
        output_schema,
        output_path,
        annotations: annotations(parts.kind, &meta.annotations),
        meta: meta.meta.map(|m| m.into_iter().collect()),
        injects,
    })
}

/// The operation alone, with the fragments it uses, so the pipeline gets just what it runs.
fn standalone_document(
    operation: &query::OperationDefinition,
    fragments: &HashMap<&str, &query::FragmentDefinition>,
) -> query::Document {
    let mut used = Vec::new();
    let mut seen = HashSet::new();
    let mut queue = vec![selection_set_of(operation)];
    while let Some(selection_set) = queue.pop() {
        for spread in spreads(selection_set) {
            if !seen.insert(spread) {
                continue;
            }
            let Some(fragment) = fragments.get(spread) else {
                // validation reports it
                continue;
            };
            queue.push(&fragment.selection_set);
            used.push(query::Definition::Fragment((*fragment).clone()));
        }
    }
    let mut definitions = vec![query::Definition::Operation(operation.clone())];
    definitions.extend(used);
    query::Document { definitions }
}

fn selection_set_of(operation: &query::OperationDefinition) -> &query::SelectionSet {
    match operation {
        query::OperationDefinition::SelectionSet(s) => s,
        query::OperationDefinition::Query(q) => &q.selection_set,
        query::OperationDefinition::Mutation(m) => &m.selection_set,
        query::OperationDefinition::Subscription(s) => &s.selection_set,
    }
}

fn spreads(selection_set: &query::SelectionSet) -> Vec<&str> {
    let mut out = Vec::new();
    for selection in &selection_set.items {
        match selection {
            query::Selection::FragmentSpread(s) => out.push(s.fragment_name.as_str()),
            query::Selection::Field(f) => out.extend(spreads(&f.selection_set)),
            query::Selection::InlineFragment(i) => out.extend(spreads(&i.selection_set)),
        }
    }
    out
}

fn join_validation_errors(errors: &[ValidationError]) -> String {
    errors
        .iter()
        .map(|e| e.message.as_str())
        .collect::<Vec<_>>()
        .join("; ")
}

fn narrow<'a>(schema: &'a Value, path: &[String]) -> Option<&'a Value> {
    let mut current = schema;
    for key in path {
        current = current.get("properties")?.get(key)?;
    }
    Some(current)
}

/// MCP wants an object at the root of `outputSchema`. A nullable object becomes a plain one,
/// anything else (a list, a scalar) gets no output schema.
fn as_object_schema(schema: &Value) -> Option<Value> {
    let is_object = match schema.get("type") {
        Some(Value::String(t)) => t == "object",
        Some(Value::Array(ts)) => ts.iter().any(|t| t == "object"),
        _ => false,
    };
    if !is_object {
        return None;
    }
    let mut schema = schema.clone();
    schema["type"] = "object".into();
    Some(schema)
}

fn single_root_field_description(
    ctx: &BuildContext,
    root_type: &str,
    selection_set: &query::SelectionSet,
) -> Option<String> {
    let [query::Selection::Field(field)] = selection_set.items.as_slice() else {
        return None;
    };
    ctx.types
        .get(root_type)?
        .field_by_name(&field.name)?
        .description
        .clone()
}

/// Queries are read-only. Mutations aren't, and keep the spec's defaults (destructive, not
/// idempotent) unless the front matter says otherwise.
fn annotations(kind: ToolKind, overrides: &Annotations) -> Value {
    let read_only = overrides.read_only_hint.unwrap_or(kind == ToolKind::Query);
    let mut out = json!({ "readOnlyHint": read_only });
    let extra = [
        ("destructiveHint", overrides.destructive_hint),
        ("idempotentHint", overrides.idempotent_hint),
        ("openWorldHint", overrides.open_world_hint),
    ];
    for (key, value) in extra {
        if let Some(value) = value {
            out[key] = value.into();
        }
    }
    out
}

/// `GetUser` -> `get_user`, `getHTTPStatus` -> `get_http_status`.
pub fn snake_case(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len() + 4);
    for (i, c) in chars.iter().enumerate() {
        if c.is_uppercase() && i > 0 {
            let prev = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if prev.is_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_uppercase() && next_is_lower)
            {
                out.push('_');
            }
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// What MCP allows in a tool name.
fn check_tool_name(name: &str) -> Result<(), String> {
    let valid_chars = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if name.is_empty() || name.len() > 128 || !valid_chars {
        return Err(format!(
            "tool name '{name}' isn't valid, use 1-128 of A-Z a-z 0-9 _ - ."
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use graphql_tools::parser::parse_schema;

    const SDL: &str = r#"
        schema { query: Query mutation: Mutation }
        type Query {
          "Look up one user."
          user(id: ID!, tenant: ID): User
          users: [User!]!
        }
        type Mutation { rename(id: ID!, name: String!): User }
        type User { id: ID!, name: String, friends: [User!]! }
        type Subscription { tick: Int }
        scalar ID scalar String scalar Int scalar Boolean scalar Float
    "#;

    fn build(text: &str) -> (Vec<Tool>, Vec<String>) {
        let schema = parse_schema::<String>(SDL).unwrap().into_static();
        let plan = graphql_tools::validation::rules::default_rules_validation_plan();
        let ctx = BuildContext {
            schema: &schema,
            types: json_schema::type_map(&schema),
            validation_plan: &plan,
        };
        build_documents(
            &ctx,
            &[SourceDocument {
                origin: "test.graphql".into(),
                text: text.into(),
            }],
        )
    }

    #[test]
    fn snake_case_names() {
        assert_eq!(snake_case("GetUser"), "get_user");
        assert_eq!(snake_case("getHTTPStatus"), "get_http_status");
        assert_eq!(snake_case("user2Name"), "user2_name");
        assert_eq!(snake_case("already_snake"), "already_snake");
    }

    #[test]
    fn query_becomes_a_read_only_tool() {
        let (tools, errors) = build(
            r#"
            """
            ---
            title: Get user
            annotations: { openWorldHint: false }
            ---
            Looks up a user.
            """
            query GetUser(
              "The user's id." $id: ID!
              """
              ---
              inject: .request.jwt.claims.tenant
              ---
              """
              $tenant: ID
            ) { user(id: $id, tenant: $tenant) { ...U } }
            fragment U on User { id name }
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
        let tool = &tools[0];
        assert_eq!(tool.name, "get_user");
        assert_eq!(tool.title.as_deref(), Some("Get user"));
        assert_eq!(tool.description.as_deref(), Some("Looks up a user."));
        assert_eq!(
            tool.annotations,
            json!({ "readOnlyHint": true, "openWorldHint": false })
        );
        // tenant is injected, the agent never sees it
        assert_eq!(tool.input_schema["required"], json!(["id"]));
        assert!(tool.input_schema["properties"].get("tenant").is_none());
        assert_eq!(tool.injects[0].0, "tenant");
        // the fragment travels with the operation, descriptions don't
        assert!(tool.document.contains("fragment U on User"));
        assert!(!tool.document.contains("Looks up"));
        assert_eq!(tool.output_schema.as_ref().unwrap()["type"], "object");
    }

    #[test]
    fn mutation_keeps_spec_defaults() {
        let (tools, _) = build(
            "mutation Rename($id: ID!, $name: String!) { rename(id: $id, name: $name) { id } }",
        );
        assert_eq!(tools[0].annotations, json!({ "readOnlyHint": false }));
    }

    #[test]
    fn falls_back_to_root_field_description() {
        let (tools, _) = build("query GetUser($id: ID!) { user(id: $id) { id } }");
        assert_eq!(tools[0].description.as_deref(), Some("Look up one user."));
    }

    #[test]
    fn output_path_narrows_and_drops_non_objects() {
        let (tools, errors) = build(
            r#"
            "---\noutput_path: user\n---" query A($id: ID!) { user(id: $id) { id } }
            "---\noutput_path: users\n---" query B { users { id } }
            "---\noutput_path: nope\n---" query C { users { id } }
            "#,
        );
        assert_eq!(tools.len(), 2);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("output_path"));
        let a = &tools[0];
        assert_eq!(
            a.output_schema.as_ref().unwrap()["properties"]["id"]["type"],
            "string"
        );
        // a list can't be an MCP output schema
        assert!(tools[1].output_schema.is_none());
    }

    #[test]
    fn errors_per_operation() {
        let (tools, errors) = build(
            r#"
            query Good { users { id } }
            query Bad { users { nope } }
            { users { id } }
            subscription S { tick }
            "---\nnmae: typo\n---" query Typo { users { id } }
            "#,
        );
        assert_eq!(tools.len(), 1);
        assert_eq!(errors.len(), 4, "{errors:?}");
    }

    #[test]
    fn bad_inject_expression_is_an_error() {
        let (_, errors) = build(
            r#"query A("---\ninject: this is not vrl (\n---" $id: ID!) { user(id: $id) { id } }"#,
        );
        assert!(errors[0].contains("inject"), "{errors:?}");
    }
}
