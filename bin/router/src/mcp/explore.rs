//! Opt-in tools to look around the schema and run any operation.

use std::collections::{HashMap, HashSet, VecDeque};

use graphql_tools::{parser::parse_query, static_graphql::schema, validation::validate::validate};
use serde_json::{json, Map, Value};

use crate::{
    config::mcp::{McpExecuteMode, McpExploreConfig},
    mcp::{tool_error, CallContext},
    schema_state::SelectedSupergraph,
};

/// `search` stops adding types once its answer is this long, so it can't flood the context.
const SEARCH_BUDGET: usize = 12_000;

pub fn tool_definitions(config: &McpExploreConfig) -> Vec<Value> {
    let mut tools = Vec::new();
    if config.enabled {
        tools.push(json!({
            "name": "search",
            "title": "Search the schema",
            "description": "Finds types and fields that match the given words and returns them as GraphQL SDL. Start here to learn what the API offers.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "terms": { "type": "string", "description": "Words to look for, like \"user orders\"." }
                },
                "required": ["terms"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        }));
        tools.push(json!({
            "name": "introspect",
            "title": "Show a type",
            "description": "Returns one type as GraphQL SDL, plus the types its fields use, `depth` levels deep.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "type": { "type": "string", "description": "The type name, like \"User\"." },
                    "depth": { "type": "integer", "minimum": 0, "maximum": 3, "default": 1 }
                },
                "required": ["type"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        }));
        tools.push(json!({
            "name": "validate",
            "title": "Validate an operation",
            "description": "Checks a GraphQL operation against the schema without running it.",
            "inputSchema": {
                "type": "object",
                "properties": { "query": { "type": "string" } },
                "required": ["query"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        }));
    }
    if config.execute != McpExecuteMode::Off {
        let what = match config.execute {
            McpExecuteMode::All => "a query or mutation",
            _ => "a query (mutations aren't allowed)",
        };
        tools.push(json!({
            "name": "execute",
            "title": "Run an operation",
            "description": format!("Runs {what} and returns the GraphQL response."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "variables": { "type": "object" },
                    "operationName": { "type": "string" }
                },
                "required": ["query"],
                "additionalProperties": false
            },
            "annotations": {
                "readOnlyHint": config.execute != McpExecuteMode::All,
                "openWorldHint": false
            }
        }));
    }
    tools
}

/// `None` when `name` isn't an explore tool that's turned on.
pub async fn call(
    ctx: &CallContext<'_>,
    supergraph: &SelectedSupergraph,
    name: &str,
    arguments: &Map<String, Value>,
) -> Option<Value> {
    let config = &ctx.mcp.config.explore;
    let schema = &supergraph.snapshot.planner.consumer_schema.document;
    let text = |key: &str| {
        arguments
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };

    let result = match name {
        "search" if config.enabled => text_result(search(schema, text("terms"))),
        "introspect" if config.enabled => {
            let depth = arguments
                .get("depth")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .min(3) as usize;
            match introspect(schema, text("type"), depth) {
                Some(sdl) => text_result(sdl),
                None => tool_error(format!("no type named '{}'", text("type"))),
            }
        }
        "validate" if config.enabled => {
            let errors = validation_errors(ctx, schema, text("query"));
            if errors.is_empty() {
                text_result("valid".to_string())
            } else {
                tool_error(with_schema_hints(&errors.join("\n"), schema))
            }
        }
        "execute" if config.execute != McpExecuteMode::Off => {
            execute(ctx, supergraph, config.execute, arguments).await
        }
        _ => return None,
    };
    Some(result)
}

fn text_result(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": false })
}

fn validation_errors(ctx: &CallContext<'_>, schema: &schema::Document, text: &str) -> Vec<String> {
    let document = match parse_query::<String>(text) {
        Ok(document) => document.into_static(),
        Err(err) => return vec![err.to_string()],
    };
    validate(schema, &document, &ctx.app.shared.validation_plan)
        .into_iter()
        .map(|e| e.message)
        .collect()
}

async fn execute(
    ctx: &CallContext<'_>,
    supergraph: &SelectedSupergraph,
    mode: McpExecuteMode,
    arguments: &Map<String, Value>,
) -> Value {
    let Some(text) = arguments.get("query").and_then(Value::as_str) else {
        return tool_error("`query` is required".to_string());
    };
    let operation_name = arguments
        .get("operationName")
        .and_then(Value::as_str)
        .map(str::to_string);
    let variables = match arguments.get("variables") {
        Some(Value::Object(v)) => v.clone(),
        _ => Map::new(),
    };

    if let Err(err) = check_operation_kind(text, operation_name.as_deref(), mode) {
        return tool_error(err);
    }

    let schema = &supergraph.snapshot.planner.consumer_schema.document;
    match ctx
        .run_graphql(
            text.to_string(),
            operation_name,
            variables,
            supergraph,
            "execute",
        )
        .await
    {
        Ok(response) => {
            let text = response.to_string();
            if super::has_errors(&response) {
                tool_error(with_schema_hints(&text, schema))
            } else {
                text_result(text)
            }
        }
        Err(err) => tool_error(err),
    }
}

/// `queries` mode stops mutations before they get anywhere near planning. Subscriptions never
/// run, there's no stream to send them on.
fn check_operation_kind(
    text: &str,
    operation_name: Option<&str>,
    mode: McpExecuteMode,
) -> Result<(), String> {
    // a parse error is the pipeline's to report, with its usual message
    let Ok(document) = parse_query::<String>(text) else {
        return Ok(());
    };
    use graphql_tools::parser::query as q;
    for definition in &document.definitions {
        let q::Definition::Operation(operation) = definition else {
            continue;
        };
        let (name, is_mutation, is_subscription) = match operation {
            q::OperationDefinition::Query(o) => (o.name.as_deref(), false, false),
            q::OperationDefinition::Mutation(o) => (o.name.as_deref(), true, false),
            q::OperationDefinition::Subscription(o) => (o.name.as_deref(), false, true),
            q::OperationDefinition::SelectionSet(_) => (None, false, false),
        };
        if operation_name.is_some() && name != operation_name {
            continue;
        }
        if is_subscription {
            return Err("subscriptions can't run over MCP".to_string());
        }
        if is_mutation && mode != McpExecuteMode::All {
            return Err("mutations aren't allowed here, only queries".to_string());
        }
    }
    Ok(())
}

/// Agents guess field names. When an error says a field doesn't exist on a type, we add that
/// type's SDL so the next try can be right.
pub fn with_schema_hints(text: &str, schema: &schema::Document) -> String {
    let mut types = Vec::new();
    // validation says `Cannot query field "x" on type "User".`, the JSON response escapes the quotes
    for marker in ["on type \"", "on type \\\""] {
        let mut rest = text;
        while let Some(at) = rest.find(marker) {
            rest = &rest[at + marker.len()..];
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() && !types.contains(&name) {
                types.push(name);
            }
        }
    }

    let hints: Vec<String> = types
        .iter()
        .filter_map(|name| schema.type_by_name(name).map(|t| t.to_string()))
        .collect();
    if hints.is_empty() {
        return text.to_string();
    }
    format!("{text}\n\nTypes mentioned above:\n{}", hints.join("\n"))
}

/// Types whose name, fields or descriptions match the terms, closest to the root types first.
pub fn search(schema: &schema::Document, terms: &str) -> String {
    let terms: Vec<String> = terms
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect();
    if terms.is_empty() {
        return "give me some words to look for".to_string();
    }

    let depths = depth_from_roots(schema);
    let mut scored: Vec<(usize, usize, &schema::TypeDefinition)> = Vec::new();
    for definition in &schema.definitions {
        let schema::Definition::TypeDefinition(t) = definition else {
            continue;
        };
        if t.name().starts_with("__") {
            continue;
        }
        let score = score(t, &terms);
        if score == 0 {
            continue;
        }
        let depth = depths.get(t.name()).copied().unwrap_or(usize::MAX);
        scored.push((score, depth, t));
    }
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.name().cmp(b.2.name()))
    });

    let mut out = String::new();
    for (_, _, t) in scored {
        let sdl = t.to_string();
        if !out.is_empty() && out.len() + sdl.len() > SEARCH_BUDGET {
            out.push_str("\n# more types matched, search with narrower words to see them\n");
            break;
        }
        out.push_str(&sdl);
        out.push('\n');
    }
    if out.is_empty() {
        return "nothing matched".to_string();
    }
    out
}

fn score(t: &schema::TypeDefinition, terms: &[String]) -> usize {
    let hit = |text: &str, weight: usize| -> usize {
        let text = text.to_lowercase();
        terms
            .iter()
            .filter(|term| text.contains(term.as_str()))
            .count()
            * weight
    };
    let mut score = hit(t.name(), 4);
    let (description, fields): (Option<&String>, Vec<(&str, Option<&String>)>) = match t {
        schema::TypeDefinition::Object(o) => (
            o.description.as_ref(),
            o.fields
                .iter()
                .map(|f| (f.name.as_str(), f.description.as_ref()))
                .collect(),
        ),
        schema::TypeDefinition::Interface(i) => (
            i.description.as_ref(),
            i.fields
                .iter()
                .map(|f| (f.name.as_str(), f.description.as_ref()))
                .collect(),
        ),
        schema::TypeDefinition::InputObject(i) => (
            i.description.as_ref(),
            i.fields
                .iter()
                .map(|f| (f.name.as_str(), f.description.as_ref()))
                .collect(),
        ),
        schema::TypeDefinition::Enum(e) => (
            e.description.as_ref(),
            e.values
                .iter()
                .map(|v| (v.name.as_str(), v.description.as_ref()))
                .collect(),
        ),
        schema::TypeDefinition::Union(u) => (u.description.as_ref(), Vec::new()),
        schema::TypeDefinition::Scalar(s) => (s.description.as_ref(), Vec::new()),
    };
    if let Some(description) = description {
        score += hit(description, 1);
    }
    for (name, description) in fields {
        score += hit(name, 2);
        if let Some(description) = description {
            score += hit(description, 1);
        }
    }
    score
}

/// How many hops each type is from a root type, following field types.
fn depth_from_roots(schema: &schema::Document) -> HashMap<String, usize> {
    let types = schema.type_map();
    let mut depths = HashMap::new();
    let mut queue = VecDeque::new();
    let roots = [
        Some(schema.query_type().name.as_str()),
        schema.mutation_type().map(|t| t.name.as_str()),
        schema.subscription_type().map(|t| t.name.as_str()),
    ];
    for root in roots.into_iter().flatten() {
        depths.insert(root.to_string(), 0);
        queue.push_back(root.to_string());
    }
    while let Some(name) = queue.pop_front() {
        let depth = depths[&name];
        let Some(t) = types.get(name.as_str()) else {
            continue;
        };
        for next in referenced_types(t) {
            if !depths.contains_key(next) {
                depths.insert(next.to_string(), depth + 1);
                queue.push_back(next.to_string());
            }
        }
    }
    depths
}

fn referenced_types(t: &schema::TypeDefinition) -> Vec<&str> {
    match t {
        schema::TypeDefinition::Object(o) => fields_types(&o.fields),
        schema::TypeDefinition::Interface(i) => fields_types(&i.fields),
        schema::TypeDefinition::InputObject(i) => {
            i.fields.iter().map(|f| f.value_type.inner_type()).collect()
        }
        schema::TypeDefinition::Union(u) => u.types.iter().map(String::as_str).collect(),
        _ => Vec::new(),
    }
}

fn fields_types(fields: &[schema::Field]) -> Vec<&str> {
    let mut out = Vec::new();
    for field in fields {
        out.push(field.field_type.inner_type());
        out.extend(field.arguments.iter().map(|a| a.value_type.inner_type()));
    }
    out
}

pub fn introspect(schema: &schema::Document, name: &str, depth: usize) -> Option<String> {
    let types = schema.type_map();
    types.get(name)?;

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut level = vec![name];
    for _ in 0..=depth {
        let mut next = Vec::new();
        for type_name in level {
            if !seen.insert(type_name) {
                continue;
            }
            let Some(t) = types.get(type_name) else {
                continue;
            };
            out.push(t.to_string());
            next.extend(referenced_types(t));
        }
        level = next;
    }
    Some(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use graphql_tools::parser::parse_schema;

    const SDL: &str = r#"
        type Query { user(id: ID!): User, shop: Shop }
        "A person." type User { id: ID!, name: String, orders: [Order!]! }
        type Order { id: ID!, total: Int! }
        type Shop { name: String }
    "#;

    fn schema() -> schema::Document {
        parse_schema::<String>(SDL).unwrap().into_static()
    }

    #[test]
    fn search_ranks_matches() {
        let out = search(&schema(), "order");
        // Order matches by name, User by a field, Shop not at all
        assert!(out.find("type Order").unwrap() < out.find("type User").unwrap());
        assert!(!out.contains("type Shop"));
        assert_eq!(search(&schema(), "zzz"), "nothing matched");
    }

    #[test]
    fn introspect_follows_depth() {
        let s = schema();
        let zero = introspect(&s, "User", 0).unwrap();
        assert!(zero.contains("type User") && !zero.contains("type Order"));
        let one = introspect(&s, "User", 1).unwrap();
        assert!(one.contains("type Order"));
        assert!(introspect(&s, "Nope", 1).is_none());
    }

    #[test]
    fn hints_add_the_type() {
        let out = with_schema_hints(r#"Cannot query field "nme" on type "User"."#, &schema());
        assert!(out.contains("type User"), "{out}");
        let escaped = with_schema_hints(
            r#"{"message":"Cannot query field \"nme\" on type \"User\"."}"#,
            &schema(),
        );
        assert!(escaped.contains("type User"), "{escaped}");
    }

    #[test]
    fn queries_mode_blocks_mutations() {
        assert!(check_operation_kind("mutation { a }", None, McpExecuteMode::Queries).is_err());
        assert!(check_operation_kind("mutation { a }", None, McpExecuteMode::All).is_ok());
        assert!(check_operation_kind("subscription { a }", None, McpExecuteMode::All).is_err());
        assert!(check_operation_kind(
            "query A { a } mutation B { b }",
            Some("A"),
            McpExecuteMode::Queries
        )
        .is_ok());
    }
}
