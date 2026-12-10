//! Mock-subgraph harness for `TestSubgraphsBuilder.with_on_request`.
//!
//! Accepts a JSON description of canned subgraph responses and turns it into
//! an `on_request` closure that:
//!
//! * Routes each incoming HTTP request to a per-subgraph mock based on the
//!   request path (`/{subgraph_name}`).
//! * Parses the GraphQL request body, walks the operation's top-level
//!   selection set and resolves each field against the subgraph's mock map
//!   (with field aliases respected and full selection-set walking for nested
//!   objects/lists). Fields with arguments first look up a key such as
//!   `price(currency: "EUR")`; `@skip` and `@include` are applied.
//! * Handles federation's `_entities` resolver by matching each
//!   `representations[i]` against the configured `entities: [..]` list using
//!   the rule "entity has at least all of representation's fields".
//!
//! This is intentionally a small, schema-less executor: it knows nothing
//! about the subgraph schema, just walks the query AST against pre-baked
//! JSON. That is enough to feed the demand-control fixtures.

use std::collections::BTreeMap;

use bytes::Bytes;
use hive_graphql_doc::doc::{self, Doc, Field, OpKind, Range, Sel, Value};
use serde_json::{json, Value as JsonValue};

use super::{RequestLike, ResponseLike};

/// Build an `on_request` closure compatible with `TestSubgraphsBuilder.with_on_request`
/// from a JSON description of canned subgraph responses:
///
/// ```json
/// {
///   "subgraphName": {
///     "query": { "rootField": ... },
///     "mutation": { "rootField": ... },
///     "entities": [ { "__typename": "X", "id": "1", ... }, ... ]
///   }
/// }
/// ```
pub fn mock_subgraphs(
    config: JsonValue,
) -> impl Fn(RequestLike) -> Option<ResponseLike> + Send + Sync + 'static {
    let configs: BTreeMap<String, SubgraphMock> = config
        .as_object()
        .expect("mock_subgraphs: top-level must be an object")
        .iter()
        .map(|(name, value)| (name.clone(), SubgraphMock::from_json(value)))
        .collect();

    move |req: RequestLike| {
        let subgraph_name = req.path.trim_start_matches('/').to_string();
        let mock = configs.get(&subgraph_name)?;
        let body = req.body.as_ref()?;
        let response_json = mock.handle(body);
        Some(ResponseLike {
            status: axum::http::StatusCode::OK,
            headers: {
                let mut h = http::HeaderMap::new();
                h.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                h
            },
            body: Some(Bytes::from(response_json.to_string())),
        })
    }
}

#[derive(Debug, Clone)]
struct SubgraphMock {
    query: JsonValue,
    mutation: Option<JsonValue>,
    entities: Vec<JsonValue>,
}

impl SubgraphMock {
    fn from_json(value: &JsonValue) -> Self {
        Self {
            query: value.get("query").cloned().unwrap_or_else(|| json!({})),
            mutation: value.get("mutation").cloned(),
            entities: value
                .get("entities")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default(),
        }
    }

    fn handle(&self, body_bytes: &[u8]) -> JsonValue {
        let request: JsonValue = match serde_json::from_slice(body_bytes) {
            Ok(v) => v,
            Err(e) => return error_response(format!("invalid JSON body: {e}")),
        };

        let query_str = match request.get("query").and_then(|q| q.as_str()) {
            Some(q) => q,
            None => return error_response("missing `query` in subgraph request"),
        };
        let variables = request
            .get("variables")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let operation_name = request.get("operationName").and_then(|n| n.as_str());

        let document = match doc::parse(query_str) {
            Ok(d) => d,
            Err(e) => return error_response(format!("parse error: {e:?}")),
        };
        // the mock harness doesn't pick by `operationName`, the first operation it is
        let _ = operation_name;
        let Some(operation) = document.ops.first() else {
            return error_response("no operation in subgraph query");
        };
        let is_mutation = match operation.kind {
            OpKind::Shorthand | OpKind::Query => false,
            OpKind::Mutation => true,
            OpKind::Subscription => {
                return error_response("subscription not supported in mock harness");
            }
        };

        let root = if is_mutation {
            match self.mutation.as_ref() {
                Some(m) => m,
                None => return error_response("mutation not configured for subgraph"),
            }
        } else {
            &self.query
        };

        let ctx = Ctx {
            doc: &document,
            variables: &variables,
        };
        let data = self.resolve_selection_set(&ctx, operation.set, root);

        json!({ "data": data })
    }

    fn resolve_selection_set(&self, ctx: &Ctx, set: Range, parent: &JsonValue) -> JsonValue {
        let mut out = serde_json::Map::new();
        for &sel in ctx.doc.set(set) {
            self.collect_selection(ctx, sel, parent, &mut out);
        }
        JsonValue::Object(out)
    }

    fn collect_selection(
        &self,
        ctx: &Ctx,
        selection: Sel,
        parent: &JsonValue,
        out: &mut serde_json::Map<String, JsonValue>,
    ) {
        if !is_included(ctx, ctx.doc.sel_dirs(selection)) {
            return;
        }
        match selection {
            Sel::Field(i) => {
                let field = &ctx.doc.fields[i as usize];
                let key = field.alias.unwrap_or(field.name).to_string();
                let value = self.resolve_field(ctx, field, parent);
                // a key selected twice is one field with both selections, like a real subgraph
                match out.get_mut(&key) {
                    Some(existing) => merge_json(existing, value),
                    None => {
                        out.insert(key, value);
                    }
                }
            }
            Sel::Inline(i) => {
                for &sel in ctx.doc.set(ctx.doc.inlines[i as usize].set) {
                    self.collect_selection(ctx, sel, parent, out);
                }
            }
            Sel::Spread(i) => {
                let name = ctx.doc.spreads[i as usize].name;
                if let Some(frag) = ctx.doc.frags.iter().find(|f| f.name == name) {
                    for &sel in ctx.doc.set(frag.set) {
                        self.collect_selection(ctx, sel, parent, out);
                    }
                }
            }
        }
    }

    fn resolve_field(&self, ctx: &Ctx, field: &Field<'_>, parent: &JsonValue) -> JsonValue {
        // Federation entity resolver: `_entities(representations: [...]) { ... on T { ... } }`
        if field.name == "_entities" {
            let representations = ctx
                .doc
                .args(field.args)
                .iter()
                .find(|a| a.name == "representations")
                .map(|a| coerce_value(ctx, &a.value))
                .unwrap_or(JsonValue::Null);
            let representations = representations.as_array().cloned().unwrap_or_default();

            let entities: Vec<JsonValue> = representations
                .iter()
                .map(|repr| match self.find_entity(repr) {
                    Some(entity) => self.resolve_selection_set(ctx, field.set, entity),
                    None => JsonValue::Null,
                })
                .collect();
            return JsonValue::Array(entities);
        }

        // __typename: walk parent.
        if field.name == "__typename" {
            return parent.get("__typename").cloned().unwrap_or(JsonValue::Null);
        }

        let raw = arguments_key(ctx, field)
            .and_then(|key| parent.get(&key))
            .or_else(|| parent.get(field.name))
            .cloned();
        let value = match raw {
            Some(v) => v,
            None => return JsonValue::Null,
        };

        if field.set.0 == field.set.1 {
            return value;
        }
        self.walk_value(ctx, &value, field.set)
    }

    fn walk_value(&self, ctx: &Ctx, value: &JsonValue, set: Range) -> JsonValue {
        match value {
            JsonValue::Array(items) => JsonValue::Array(
                items
                    .iter()
                    .map(|item| self.walk_value(ctx, item, set))
                    .collect(),
            ),
            JsonValue::Object(_) => self.resolve_selection_set(ctx, set, value),
            JsonValue::Null => JsonValue::Null,
            other => other.clone(),
        }
    }

    fn find_entity(&self, representation: &JsonValue) -> Option<&JsonValue> {
        let repr_obj = representation.as_object()?;
        self.entities.iter().find(|entity| {
            let entity_obj = match entity.as_object() {
                Some(o) => o,
                None => return false,
            };
            repr_obj
                .iter()
                .all(|(k, v)| entity_obj.get(k).is_some_and(|ev| is_a_match(ev, v)))
        })
    }
}

/// The request being answered
struct Ctx<'d, 'a> {
    doc: &'d Doc<'a>,
    variables: &'d JsonValue,
}

/// Merges the value of a key's second selection into its first: objects key by key, lists
/// item by item, anything else is the same value twice.
fn merge_json(into: &mut JsonValue, from: JsonValue) {
    match (into, from) {
        (JsonValue::Object(a), JsonValue::Object(b)) => {
            for (k, v) in b {
                match a.get_mut(&k) {
                    Some(existing) => merge_json(existing, v),
                    None => {
                        a.insert(k, v);
                    }
                }
            }
        }
        (JsonValue::Array(a), JsonValue::Array(b)) => {
            for (x, y) in a.iter_mut().zip(b) {
                merge_json(x, y);
            }
        }
        _ => {}
    }
}

/// Applies `@skip` and `@include` like a real subgraph.
fn is_included(ctx: &Ctx, directives: &[doc::Dir<'_>]) -> bool {
    directives.iter().all(|directive| {
        let condition = ctx
            .doc
            .args(directive.args)
            .iter()
            .find(|a| a.name == "if")
            .map(|a| coerce_value(ctx, &a.value));
        !matches!(
            (directive.name, condition),
            ("skip", Some(JsonValue::Bool(true))) | ("include", Some(JsonValue::Bool(false)))
        )
    })
}

/// Renders an argument-bearing field as `name(arg: value, ...)` for keyed mock lookup.
fn arguments_key(ctx: &Ctx, field: &Field<'_>) -> Option<String> {
    let args = ctx.doc.args(field.args);
    if args.is_empty() {
        return None;
    }
    let arguments: Vec<String> = args
        .iter()
        .map(|a| format!("{}: {}", a.name, coerce_value(ctx, &a.value)))
        .collect();
    Some(format!("{}({})", field.name, arguments.join(", ")))
}

/// "Entity contains at least every field of the representation" check.
fn is_a_match(entity: &JsonValue, repr: &JsonValue) -> bool {
    match (entity, repr) {
        (JsonValue::String(a), JsonValue::String(b)) => a == b,
        (JsonValue::Number(a), JsonValue::Number(b)) => a == b,
        (JsonValue::Bool(a), JsonValue::Bool(b)) => a == b,
        (JsonValue::Null, JsonValue::Null) => true,
        (JsonValue::Object(eo), JsonValue::Object(ro)) => ro
            .iter()
            .all(|(k, v)| eo.get(k).is_some_and(|ev| is_a_match(ev, v))),
        (JsonValue::Array(ea), JsonValue::Array(ra)) => {
            ea.len() == ra.len() && ea.iter().all(|av| ra.iter().any(|bv| is_a_match(av, bv)))
        }
        _ => false,
    }
}

fn coerce_value(ctx: &Ctx, value: &Value<'_>) -> JsonValue {
    match value {
        Value::Var(name) => ctx.variables.get(*name).cloned().unwrap_or(JsonValue::Null),
        Value::Int(i) => json!(i),
        Value::Float(f) => json!(*f),
        Value::Str(raw) => JsonValue::String(ctx.doc.string(raw).to_string()),
        Value::Bool(b) => JsonValue::Bool(*b),
        Value::Null => JsonValue::Null,
        Value::Enum(e) => JsonValue::String(e.to_string()),
        Value::List(items) => {
            JsonValue::Array(items.iter().map(|v| coerce_value(ctx, v)).collect())
        }
        Value::Object(fields) => {
            let mut out = serde_json::Map::new();
            for (k, v) in fields {
                out.insert(k.to_string(), coerce_value(ctx, v));
            }
            JsonValue::Object(out)
        }
    }
}

fn error_response(message: impl Into<String>) -> JsonValue {
    json!({
        "errors": [{
            "message": message.into(),
            "extensions": { "code": "MOCK_SUBGRAPH_ERROR" }
        }]
    })
}
