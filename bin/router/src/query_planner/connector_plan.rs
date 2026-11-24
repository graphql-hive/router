//! Precompiled Apollo Connectors metadata from composed `@join__directive` payloads.
//!
//! Templates like `{$args.id}` are split once at supergraph load into [`ArgTemplate`] parts so
//! each request only walks small vectors instead of scanning strings.

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sonic_rs::{JsonContainerTrait, JsonValueTrait};

use crate::query_planner::{
    ast::{
        merge_path::{MergePath, Segment},
        selection_item::SelectionItem,
        selection_set::{FieldSelection, SelectionSet},
        type_aware_selection::TypeAwareSelection,
    },
    federation_spec::directives::JoinDirectiveDirective,
    graph::{node::Node, Graph},
    planner::{
        fetch::{
            fetch_step_data::{FetchStepData, FetchStepKind},
            state::MultiTypeFetchStep,
        },
        tree::query_tree_node::QueryTreeNode,
    },
    state::supergraph_state::{SupergraphDefinition, SupergraphState},
};

/// Stable key for a connector-backed field (used when a cached plan JSON drops `Arc` transport).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorFetchKey {
    pub subgraph: String,
    pub parent_type: String,
    pub field: String,
}

/// Lookup field for `$this` / type-level `@connect` (matches Apollo entity connector fetches).
pub const ENTITY_CONNECTOR_FIELD: &str = "__entity";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConnectorHttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl ConnectorHttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgTemplatePart {
    Static(String),
    ArgsDotPath(Vec<String>),
    ThisDotPath(Vec<String>),
    /// `{$batch}` — whole current batch JSON (typically a JSON array of representations).
    BatchWhole,
    /// `{$batch.id}` / `{$batch.items[0].x}` — comma-joined scalar projections (batch must be a JSON array).
    BatchDotPath(Vec<String>),
}

/// Split an inner path like `foo[0].bar` into lookup segments (`foo`, `0`, `bar`).
pub fn split_connector_arg_path(path: &str) -> Vec<String> {
    let mut segs = Vec::new();
    let mut s = path.trim();
    while !s.is_empty() {
        s = s.trim_start_matches('.');
        if s.is_empty() {
            break;
        }
        if let Some(br) = s.find('[') {
            if br > 0 {
                segs.push(s[..br].to_string());
            }
            let after = &s[br + 1..];
            let Some(rbr) = after.find(']') else {
                break;
            };
            segs.push(after[..rbr].trim().to_string());
            s = after.get(rbr + 1..).unwrap_or("");
        } else if let Some(dot) = s.find('.') {
            segs.push(s[..dot].to_string());
            s = &s[dot + 1..];
        } else {
            segs.push(s.to_string());
            break;
        }
    }
    segs
}

/// Precompiled `{$args.a.b}` / `{$this.id}` / `{$batch…}` template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgTemplate(pub Vec<ArgTemplatePart>);

impl ArgTemplate {
    pub fn compile(template: &str) -> Self {
        const ARGS: &str = "{$args.";
        const THIS: &str = "{$this.";
        const BATCH_PATH: &str = "{$batch.";
        const BATCH_WHOLE: &str = "{$batch}";
        let mut parts: Vec<ArgTemplatePart> = Vec::new();
        let mut rest = template;

        while !rest.is_empty() {
            let pos_args = rest.find(ARGS);
            let pos_this = rest.find(THIS);
            let pos_batch_path = rest.find(BATCH_PATH);
            let pos_batch_whole = rest.find(BATCH_WHOLE);
            let take = [
                pos_args.map(|p| (p, 0usize)),
                pos_this.map(|p| (p, 1usize)),
                pos_batch_path.map(|p| (p, 2usize)),
                pos_batch_whole.map(|p| (p, 3usize)),
            ]
            .into_iter()
            .flatten()
            .min_by_key(|(p, _)| *p);
            let Some((start, kind_ix)) = take else {
                parts.push(ArgTemplatePart::Static(rest.to_string()));
                break;
            };
            if start > 0 {
                parts.push(ArgTemplatePart::Static(rest[..start].to_string()));
            }
            match kind_ix {
                0 => {
                    let after = &rest[start + ARGS.len()..];
                    let Some(end_rel) = after.find('}') else {
                        parts.push(ArgTemplatePart::Static(rest[start..].to_string()));
                        break;
                    };
                    let path = after[..end_rel].trim();
                    let segs = split_connector_arg_path(path);
                    parts.push(ArgTemplatePart::ArgsDotPath(segs));
                    rest = &after[end_rel + 1..];
                }
                1 => {
                    let after = &rest[start + THIS.len()..];
                    let Some(end_rel) = after.find('}') else {
                        parts.push(ArgTemplatePart::Static(rest[start..].to_string()));
                        break;
                    };
                    let path = after[..end_rel].trim();
                    let segs = split_connector_arg_path(path);
                    parts.push(ArgTemplatePart::ThisDotPath(segs));
                    rest = &after[end_rel + 1..];
                }
                2 => {
                    let after = &rest[start + BATCH_PATH.len()..];
                    let Some(end_rel) = after.find('}') else {
                        parts.push(ArgTemplatePart::Static(rest[start..].to_string()));
                        break;
                    };
                    let path = after[..end_rel].trim();
                    let segs = split_connector_arg_path(path);
                    parts.push(ArgTemplatePart::BatchDotPath(segs));
                    rest = &after[end_rel + 1..];
                }
                _ => {
                    parts.push(ArgTemplatePart::BatchWhole);
                    rest = &rest[start + BATCH_WHOLE.len()..];
                }
            }
        }
        if parts.is_empty() {
            parts.push(ArgTemplatePart::Static(String::new()));
        }
        Self(parts)
    }

    pub fn uses_batch_variable(&self) -> bool {
        self.0.iter().any(|p| {
            matches!(
                p,
                ArgTemplatePart::BatchWhole | ArgTemplatePart::BatchDotPath(_)
            )
        })
    }

    pub fn render(
        &self,
        args: &sonic_rs::Value,
        this: Option<&sonic_rs::Value>,
    ) -> Result<String, String> {
        self.render_with_batch(args, this, None)
    }

    pub fn render_with_batch(
        &self,
        args: &sonic_rs::Value,
        this: Option<&sonic_rs::Value>,
        batch: Option<&sonic_rs::Value>,
    ) -> Result<String, String> {
        let mut out = String::new();
        for p in &self.0 {
            match p {
                ArgTemplatePart::Static(s) => out.push_str(s),
                ArgTemplatePart::ArgsDotPath(path) => {
                    let v = dot_path_lookup_str(args, path).unwrap_or_default();
                    out.push_str(&v);
                }
                ArgTemplatePart::ThisDotPath(path) => {
                    let v = this
                        .and_then(|t| dot_path_lookup_str(t, path))
                        .unwrap_or_default();
                    out.push_str(&v);
                }
                ArgTemplatePart::BatchWhole => {
                    let b = batch.ok_or_else(|| {
                        "{$batch} used without batch context (expected _entities batch fetch)"
                            .to_string()
                    })?;
                    out.push_str(
                        &sonic_rs::to_string(b)
                            .map_err(|e| format!("connector: failed to serialize $batch: {e}"))?,
                    );
                }
                ArgTemplatePart::BatchDotPath(path) => {
                    let b = batch.ok_or_else(|| {
                        "{$batch…} used without batch context (expected _entities batch fetch)"
                            .to_string()
                    })?;
                    out.push_str(&render_batch_dot_path(b, path)?);
                }
            }
        }
        Ok(out)
    }
}

fn render_batch_dot_path(batch: &sonic_rs::Value, path: &[String]) -> Result<String, String> {
    if path.is_empty() {
        return sonic_rs::to_string(batch)
            .map_err(|e| format!("connector: failed to serialize $batch: {e}"));
    }
    let arr = batch.as_array().ok_or_else(|| {
        "$batch field projection requires the batch value to be a JSON array".to_string()
    })?;
    let mut vals = Vec::with_capacity(arr.len());
    for el in arr.iter() {
        let s = dot_path_lookup_str(el, path).unwrap_or_default();
        vals.push(s);
    }
    Ok(vals.join(","))
}

/// String used when interpolating GraphQL args / `$this` into URL templates (matches executor e2e helpers).
pub fn connector_json_scalar_as_string(v: &sonic_rs::Value) -> String {
    v.as_str()
        .map(str::to_string)
        .or_else(|| v.as_i64().map(|n| n.to_string()))
        .or_else(|| v.as_u64().map(|n| n.to_string()))
        .or_else(|| v.as_f64().map(|n| n.to_string()))
        .unwrap_or_else(|| v.to_string())
}

fn dot_path_lookup_str(root: &sonic_rs::Value, path: &[String]) -> Option<String> {
    let mut cur = root;
    for seg in path {
        cur = sonic_value_dot_step(cur, seg)?;
    }
    if cur.is_null() {
        return None;
    }
    Some(connector_json_scalar_as_string(cur))
}

/// Dot-path segment for JSON lookup: object key or array index (`0`, `1`, …).
pub fn sonic_value_dot_step<'a>(
    cur: &'a sonic_rs::Value,
    seg: &str,
) -> Option<&'a sonic_rs::Value> {
    if let Ok(idx) = seg.parse::<usize>() {
        let arr = cur.as_array()?;
        arr.iter().nth(idx)
    } else {
        cur.get(seg)
    }
}

/// One resolved `@source` entry.
#[derive(Debug, Clone)]
pub struct ConnectorSourcePlan {
    pub base_url: String,
    /// `@source(http.queryParams:)` — key + value template (string/scalar or `{$args…}` / `{$this…}`).
    pub query_param_templates: Vec<(String, ArgTemplate)>,
    /// `@source(http.path:)` — extra path segment templates (joined in order).
    pub path_segment_templates: Vec<ArgTemplate>,
    /// `@source(http.headers:)` — applied before `@connect` headers (same name: connect wins).
    pub headers: Vec<(String, ArgTemplate)>,
    /// `@source(http.headers:)` `{ name, from }` entries — copy `from` from the incoming request.
    pub headers_propagate: Vec<(String, String)>,
    /// `@source(isSuccess:)` shared default; `@connect(isSuccess:)` (when set) overrides this.
    pub is_success: ConnectorIsSuccess,
    /// `@source(errors: { message })` shared mapping; `@connect`'s value (when set) overrides this.
    pub error_message: Option<String>,
    /// `@source(errors: { extensions })` shared mapping; merged with `@connect`'s extensions
    /// expression at runtime (connect-level keys win on collision).
    pub error_extensions: Option<String>,
}

/// Subset of Apollo `@connect(batch:)` metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectorBatchSettings {
    /// Maximum number of `_entities` representations handled in one connector executor call.
    pub max_size: u32,
}

/// How HTTP status maps to “success” for connector response mapping. Apollo Connectors expose
/// `isSuccess` as a [`JSONSelection`] mapping expression that must evaluate to a boolean
/// (typically using `$status->match([...])`); the cases below cover the common literal forms
/// directly and fall back to [`Expression`](Self::Expression) for arbitrary mapping expressions
/// evaluated at runtime against the response body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ConnectorIsSuccess {
    /// Default: HTTP 2xx only.
    #[default]
    Http2xx,
    /// `isSuccess: true` or `"$(true)"` / `"true"` — always run selection (invalid JSON body
    /// still errors).
    Always,
    /// Convenience: an integer array literal, e.g. `isSuccess: [200, 404]`. Apollo's schema
    /// types `isSuccess` as a string, but this form is preserved for ergonomics; runtime treats
    /// it identically to `Expression("$status->match([200,true],[404,true],[@,false])")`.
    StatusCodes(Vec<u16>),
    /// An arbitrary mapping expression (Apollo's primary form). Evaluated at runtime over the
    /// response body with `$status` set to the HTTP status code; the result must be a boolean.
    Expression(String),
}

/// How to append `http.queryParams` from `@connect` (Apollo Connectors URL rules).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ConnectQueryParams {
    #[default]
    None,
    /// `queryParams: "$args"` — serialize GraphQL field arguments as query string (nulls omitted; arrays repeat the key).
    SpreadFieldArgs,
    /// `queryParams: { k: "v", x: "{$args.id}" }` — values compiled as [`ArgTemplate`].
    KeyValueTemplates(Vec<(String, ArgTemplate)>),
}

/// Executable connector step derived from supergraph metadata (no per-request supergraph parse).
#[derive(Debug, Clone)]
pub struct ConnectorTransportPlan {
    pub method: ConnectorHttpMethod,
    pub path: ArgTemplate,
    pub body: Option<ArgTemplate>,
    /// `@source(http.headers:)` — lower precedence than [`Self::headers`].
    pub source_headers: Vec<(String, ArgTemplate)>,
    pub headers: Vec<(String, ArgTemplate)>,
    /// `@source(http.headers:)` `{ name, from }` entries (lower precedence than [`Self::headers_propagate`]).
    pub source_headers_propagate: Vec<(String, String)>,
    /// `@connect(http.headers:)` `{ name, from }` entries.
    pub headers_propagate: Vec<(String, String)>,
    pub base_url: String,
    pub selection: String,
    /// True when a static `Content-Type: application/x-www-form-urlencoded` header is present.
    pub form_urlencoded: bool,
    /// `@connect(source:)` name from the composed schema (e.g. `ecomm`).
    pub source_name: Option<String>,
    /// Copy of `@source(http.queryParams:)` templates.
    pub source_query_param_templates: Vec<(String, ArgTemplate)>,
    pub connect_query_params: ConnectQueryParams,
    /// `@source(http.path:)` segment templates (order: these, then main `path`, then `connect_path_segments`).
    pub source_path_segments: Vec<ArgTemplate>,
    /// `@connect(http.path:)` extra segment templates.
    pub connect_path_segments: Vec<ArgTemplate>,
    pub is_success: ConnectorIsSuccess,
    /// `@connect(errors: { message: "…" })` / `@source(errors: { message: "…" })` — Apollo
    /// `JSONSelection` mapping expression evaluated against the response body when the HTTP
    /// call is not successful (the `errors.message` template). The `@connect`-level value
    /// always wins over the `@source`-level value when both are present.
    pub connector_error_message: Option<String>,
    /// `@connect(errors: { extensions: "…" })` / `@source(errors: { extensions: "…" })` —
    /// Apollo `JSONSelection` mapping expression evaluated against the response body when the
    /// HTTP call is not successful; the result (an object) is merged into the produced
    /// GraphQL error's `extensions`. `@source` properties are merged first, then `@connect`'s
    /// take precedence on collision (matching Apollo's documented merge order).
    pub connector_error_extensions: Option<String>,
    /// `@connect(batch: { maxSize })` — enables multi-representation `_entities` handling in the executor.
    pub connector_batch: Option<ConnectorBatchSettings>,
}

impl ConnectorTransportPlan {
    /// Apollo Router-style single label: `{subgraph}.{source} http: GET /path`.
    pub fn apollo_plan_label(&self, subgraph: &str) -> String {
        match self.source_name.as_deref() {
            Some(s) if !s.is_empty() => format!(
                "{}.{} http: {} {}",
                subgraph,
                s,
                self.method.as_str(),
                self.path_preview()
            ),
            _ => format!(
                "{} http: {} {}",
                subgraph,
                self.method.as_str(),
                self.path_preview()
            ),
        }
    }

    fn path_preview(&self) -> String {
        let mut s = String::new();
        for p in &self.path.0 {
            match p {
                ArgTemplatePart::Static(t) => s.push_str(t),
                ArgTemplatePart::ArgsDotPath(segs) => {
                    s.push_str("{$args.");
                    s.push_str(&segs.join("."));
                    s.push('}');
                }
                ArgTemplatePart::ThisDotPath(segs) => {
                    s.push_str("{$this.");
                    s.push_str(&segs.join("."));
                    s.push('}');
                }
                ArgTemplatePart::BatchWhole => s.push_str("{$batch}"),
                ArgTemplatePart::BatchDotPath(segs) => {
                    s.push_str("{$batch.");
                    s.push_str(&segs.join("."));
                    s.push('}');
                }
            }
        }
        s
    }

    /// True when any URL/body/header/query segment uses `{$batch}` / `{$batch.…}` (Apollo connector batching).
    pub fn uses_batch_variable(&self) -> bool {
        let t = |a: &ArgTemplate| a.uses_batch_variable();
        t(&self.path)
            || self.body.as_ref().is_some_and(t)
            || self.headers.iter().any(|(_, x)| t(x))
            || self.source_headers.iter().any(|(_, x)| t(x))
            || self.source_query_param_templates.iter().any(|(_, x)| t(x))
            || match &self.connect_query_params {
                ConnectQueryParams::KeyValueTemplates(pairs) => pairs.iter().any(|(_, x)| t(x)),
                _ => false,
            }
            || self.source_path_segments.iter().any(t)
            || self.connect_path_segments.iter().any(t)
            || self
                .connector_error_message
                .as_deref()
                .is_some_and(|s| s.contains("{$batch") || s.contains("$batch"))
            || self
                .connector_error_extensions
                .as_deref()
                .is_some_and(|s| s.contains("{$batch") || s.contains("$batch"))
    }
}

/// All connector transports for a supergraph, built once per schema load.
#[derive(Debug)]
pub struct ConnectorPlanBook {
    by_key: HashMap<ConnectorFetchKey, Arc<ConnectorTransportPlan>>,
}

impl ConnectorPlanBook {
    pub fn from_supergraph(supergraph: &SupergraphState) -> Option<Arc<Self>> {
        let mut sources: HashMap<String, ConnectorSourcePlan> = HashMap::new();
        for d in &supergraph.schema_join_directives {
            if d.name != "source" {
                continue;
            }
            let Some(args) = d.args.as_ref().and_then(|v| v.as_object()) else {
                continue;
            };
            let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(http) = args.get("http").and_then(|v| v.as_object()) else {
                continue;
            };
            let Some(base) = http.get("baseURL").and_then(|v| v.as_str()) else {
                continue;
            };
            let query_param_templates = http
                .get("queryParams")
                .and_then(query_param_templates_from_json_value)
                .unwrap_or_default();
            let path_segment_templates = path_templates_from_json_array(http, "path");
            let (headers, headers_propagate) = compile_header_templates(http);
            let is_success = parse_connector_is_success(args);
            let error_message = parse_connector_errors_field(args, "message");
            let error_extensions = parse_connector_errors_field(args, "extensions");
            sources.insert(
                name.to_string(),
                ConnectorSourcePlan {
                    base_url: base.to_string(),
                    query_param_templates,
                    path_segment_templates,
                    headers,
                    headers_propagate,
                    is_success,
                    error_message,
                    error_extensions,
                },
            );
        }

        // `known_subgraphs`: join__Graph enum value (e.g. `PRODUCTS`) -> router subgraph name (`products`).
        let graph_id_to_subgraph = &supergraph.known_subgraphs;

        let mut by_key: HashMap<ConnectorFetchKey, Arc<ConnectorTransportPlan>> = HashMap::new();

        for def in supergraph.definitions.values() {
            match def {
                SupergraphDefinition::Object(o) => {
                    for jd in &o.type_join_directives {
                        register_connect_for_join_directive(
                            &mut by_key,
                            &sources,
                            graph_id_to_subgraph,
                            o.name.as_str(),
                            ENTITY_CONNECTOR_FIELD,
                            jd,
                        );
                    }
                    for (fname, field) in &o.fields {
                        for jd in &field.join_directives {
                            register_connect_for_join_directive(
                                &mut by_key,
                                &sources,
                                graph_id_to_subgraph,
                                o.name.as_str(),
                                fname.as_str(),
                                jd,
                            );
                        }
                    }
                }
                SupergraphDefinition::Interface(i) => {
                    for jd in &i.type_join_directives {
                        register_connect_for_join_directive(
                            &mut by_key,
                            &sources,
                            graph_id_to_subgraph,
                            i.name.as_str(),
                            ENTITY_CONNECTOR_FIELD,
                            jd,
                        );
                    }
                    for (fname, field) in &i.fields {
                        for jd in &field.join_directives {
                            register_connect_for_join_directive(
                                &mut by_key,
                                &sources,
                                graph_id_to_subgraph,
                                i.name.as_str(),
                                fname.as_str(),
                                jd,
                            );
                        }
                    }
                }
                _ => {}
            }
        }

        if by_key.is_empty() {
            return None;
        }

        Some(Arc::new(Self { by_key }))
    }

    pub fn get(&self, key: &ConnectorFetchKey) -> Option<Arc<ConnectorTransportPlan>> {
        self.by_key.get(key).cloned()
    }
}

fn query_param_templates_from_json_value(
    v: &serde_json::Value,
) -> Option<Vec<(String, ArgTemplate)>> {
    let obj = v.as_object()?;
    let mut out = Vec::new();
    for (k, val) in obj {
        if val.is_null() {
            continue;
        }
        let tmpl = match val {
            serde_json::Value::String(s) => ArgTemplate::compile(s),
            serde_json::Value::Number(n) => ArgTemplate::compile(&n.to_string()),
            serde_json::Value::Bool(b) => ArgTemplate::compile(if *b { "true" } else { "false" }),
            _ => return None,
        };
        out.push((k.clone(), tmpl));
    }
    Some(out)
}

fn path_templates_from_json_array(
    http: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Vec<ArgTemplate> {
    let Some(v) = http.get(key) else {
        return Vec::new();
    };
    let Some(arr) = v.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|x| x.as_str().map(ArgTemplate::compile))
        .collect()
}

fn parse_is_success_value(v: &serde_json::Value) -> ConnectorIsSuccess {
    match v {
        serde_json::Value::Bool(true) => ConnectorIsSuccess::Always,
        serde_json::Value::Bool(false) => ConnectorIsSuccess::Http2xx,
        serde_json::Value::Array(items) => {
            let mut codes = Vec::new();
            for x in items {
                if let Some(u) = x.as_u64() {
                    if u <= u16::MAX as u64 {
                        codes.push(u as u16);
                    }
                } else if let Some(i) = x.as_i64() {
                    if i >= 0 && i <= u16::MAX as i64 {
                        codes.push(i as u16);
                    }
                }
            }
            if codes.is_empty() {
                ConnectorIsSuccess::Http2xx
            } else {
                ConnectorIsSuccess::StatusCodes(codes)
            }
        }
        serde_json::Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                ConnectorIsSuccess::Http2xx
            } else if t.eq_ignore_ascii_case("true") || t == "$(true)" {
                ConnectorIsSuccess::Always
            } else if t.eq_ignore_ascii_case("false") || t == "$(false)" {
                ConnectorIsSuccess::Http2xx
            } else {
                ConnectorIsSuccess::Expression(t.to_string())
            }
        }
        _ => ConnectorIsSuccess::Http2xx,
    }
}

fn parse_connector_is_success(args: &serde_json::Map<String, serde_json::Value>) -> ConnectorIsSuccess {
    if let Some(v) = args.get("isSuccess") {
        return parse_is_success_value(v);
    }
    args.get("http")
        .and_then(|h| h.as_object())
        .and_then(|h| h.get("isSuccess"))
        .map(parse_is_success_value)
        .unwrap_or_default()
}

/// Apollo's `errors.message` is a [`JSONSelection`] mapping expression evaluated against the
/// HTTP response body, not a plain string template. We keep the raw expression here and let the
/// runtime parse and evaluate it via [`json_selection`].
fn parse_connector_errors_field(
    args: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> Option<String> {
    let err = args.get("errors")?.as_object()?;
    let s = err.get(field)?.as_str()?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_connector_batch(
    args: &serde_json::Map<String, serde_json::Value>,
) -> Option<ConnectorBatchSettings> {
    let b = args.get("batch")?.as_object()?;
    let max_size = b
        .get("maxSize")
        .and_then(|v| v.as_u64())
        .or_else(|| b.get("max_size").and_then(|v| v.as_u64()))
        .unwrap_or(0);
    if max_size == 0 {
        return None;
    }
    Some(ConnectorBatchSettings {
        max_size: ((max_size as u32).min(10_000)).max(1),
    })
}

fn parse_connect_query_params_from_http(
    http: &serde_json::Map<String, serde_json::Value>,
) -> ConnectQueryParams {
    let Some(qp) = http.get("queryParams") else {
        return ConnectQueryParams::None;
    };
    if let Some(s) = qp.as_str() {
        if s.trim() == "$args" {
            return ConnectQueryParams::SpreadFieldArgs;
        }
    }
    if let Some(pairs) = query_param_templates_from_json_value(qp) {
        if pairs.is_empty() {
            ConnectQueryParams::None
        } else {
            ConnectQueryParams::KeyValueTemplates(pairs)
        }
    } else {
        ConnectQueryParams::None
    }
}

fn register_connect_for_join_directive(
    by_key: &mut HashMap<ConnectorFetchKey, Arc<ConnectorTransportPlan>>,
    sources: &HashMap<String, ConnectorSourcePlan>,
    graph_id_to_subgraph: &ahash::HashMap<String, String>,
    type_name: &str,
    field_key: &str,
    jd: &JoinDirectiveDirective,
) {
    if jd.name != "connect" {
        return;
    }
    let Some(args) = jd.args.as_ref().and_then(|v| v.as_object()) else {
        return;
    };
    let Some(graph_id) = jd.graphs.first() else {
        return;
    };
    let Some(subgraph_name) = graph_id_to_subgraph.get(graph_id) else {
        return;
    };
    let Some(http) = args.get("http").and_then(|v| v.as_object()) else {
        return;
    };
    let Some(pick) = pick_method_path(http) else {
        return;
    };
    let selection = args
        .get("selection")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let source_name = args
        .get("source")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let (
        base_url,
        source_query_param_templates,
        source_path_segments,
        source_headers,
        source_headers_propagate,
        source_is_success,
        source_error_message,
        source_error_extensions,
    ) = match &source_name {
        Some(s) => {
            let Some(src) = sources.get(s) else {
                return;
            };
            (
                src.base_url.clone(),
                src.query_param_templates.clone(),
                src.path_segment_templates.clone(),
                src.headers.clone(),
                src.headers_propagate.clone(),
                src.is_success.clone(),
                src.error_message.clone(),
                src.error_extensions.clone(),
            )
        }
        None => (
            String::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            ConnectorIsSuccess::default(),
            None,
            None,
        ),
    };
    let connect_query_params = parse_connect_query_params_from_http(http);
    let connect_path_segments = path_templates_from_json_array(http, "path");
    // Apollo precedence: `@connect` wins on collision; otherwise `@source` provides the default.
    let connect_is_success = parse_connector_is_success(args);
    let is_success = if matches!(connect_is_success, ConnectorIsSuccess::Http2xx) {
        source_is_success
    } else {
        connect_is_success
    };
    let connect_error_message = parse_connector_errors_field(args, "message");
    let connector_error_message = connect_error_message.or(source_error_message);
    let connect_error_extensions = parse_connector_errors_field(args, "extensions");
    // For `errors.extensions` Apollo merges source-then-connect *at runtime*; we keep both raw
    // expressions so the runtime can evaluate and merge them.
    let connector_error_extensions =
        match (source_error_extensions.as_ref(), connect_error_extensions.as_ref()) {
            (Some(s), Some(c)) => Some(format!("{s}\n{c}")),
            (Some(_), None) => source_error_extensions,
            (None, _) => connect_error_extensions,
        };
    let connector_batch = parse_connector_batch(args);
    let path = ArgTemplate::compile(&pick.1);
    let body = http
        .get("body")
        .and_then(body_template_from_json_value)
        .map(|s| ArgTemplate::compile(&s));
    let (headers, headers_propagate) = compile_header_templates(http);
    let form_urlencoded = headers_imply_form_urlencoded(&source_headers)
        || headers_imply_form_urlencoded(&headers);
    let raw_path = pick.1.clone();
    let register_entity_connector_key = raw_path.contains("{$this")
        || path.uses_batch_variable()
        || body.as_ref().is_some_and(|b| b.uses_batch_variable())
        || connect_path_segments
            .iter()
            .any(|s| s.uses_batch_variable());
    let plan = Arc::new(ConnectorTransportPlan {
        method: pick.0,
        path,
        body,
        source_headers,
        headers,
        source_headers_propagate,
        headers_propagate,
        base_url,
        selection,
        form_urlencoded,
        source_name,
        source_query_param_templates,
        connect_query_params,
        source_path_segments,
        connect_path_segments,
        is_success,
        connector_error_message,
        connector_error_extensions,
        connector_batch,
    });
    by_key.insert(
        ConnectorFetchKey {
            subgraph: subgraph_name.clone(),
            parent_type: type_name.to_string(),
            field: field_key.to_string(),
        },
        Arc::clone(&plan),
    );
    if register_entity_connector_key {
        by_key.insert(
            ConnectorFetchKey {
                subgraph: subgraph_name.clone(),
                parent_type: type_name.to_string(),
                field: ENTITY_CONNECTOR_FIELD.to_string(),
            },
            plan,
        );
    }
}

fn pick_method_path(
    http: &serde_json::Map<String, serde_json::Value>,
) -> Option<(ConnectorHttpMethod, String)> {
    http.get("GET")
        .and_then(|v| v.as_str())
        .map(|p| (ConnectorHttpMethod::Get, p.to_string()))
        .or_else(|| {
            http.get("POST")
                .and_then(|v| v.as_str())
                .map(|p| (ConnectorHttpMethod::Post, p.to_string()))
        })
        .or_else(|| {
            http.get("PUT")
                .and_then(|v| v.as_str())
                .map(|p| (ConnectorHttpMethod::Put, p.to_string()))
        })
        .or_else(|| {
            http.get("PATCH")
                .and_then(|v| v.as_str())
                .map(|p| (ConnectorHttpMethod::Patch, p.to_string()))
        })
        .or_else(|| {
            http.get("DELETE")
                .and_then(|v| v.as_str())
                .map(|p| (ConnectorHttpMethod::Delete, p.to_string()))
        })
}

fn body_template_from_json_value(v: &serde_json::Value) -> Option<String> {
    if v.is_null() {
        return None;
    }
    if let Some(s) = v.as_str() {
        return Some(s.to_string());
    }
    Some(v.to_string())
}

fn compile_header_templates(
    http: &serde_json::Map<String, serde_json::Value>,
) -> (Vec<(String, ArgTemplate)>, Vec<(String, String)>) {
    let Some(arr) = http.get("headers").and_then(|v| v.as_array()) else {
        return (Vec::new(), Vec::new());
    };
    let mut out_value: Vec<(String, ArgTemplate)> = Vec::new();
    let mut out_from: Vec<(String, String)> = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(name) = obj.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if let Some(v) = obj.get("value").and_then(|v| v.as_str()) {
            out_value.push((name.to_string(), ArgTemplate::compile(v)));
            continue;
        }
        if let Some(from) = obj.get("from").and_then(|v| v.as_str()) {
            out_from.push((name.to_string(), from.to_string()));
            continue;
        }
        // `{ name }` alone means: forward the same header from the incoming request.
        out_from.push((name.to_string(), name.to_string()));
    }
    (out_value, out_from)
}

fn headers_imply_form_urlencoded(headers: &[(String, ArgTemplate)]) -> bool {
    headers.iter().any(|(n, tmpl)| {
        n.eq_ignore_ascii_case("content-type")
            && tmpl.0.len() == 1
            && matches!(
                &tmpl.0[0],
                ArgTemplatePart::Static(s)
                    if s.trim()
                        .eq_ignore_ascii_case("application/x-www-form-urlencoded")
            )
    })
}

/// `_entities`-style fetches: one input concrete type (e.g. `Product`) → lookup [`ENTITY_CONNECTOR_FIELD`].
pub fn entity_connector_field_hint(
    step: &FetchStepData<MultiTypeFetchStep>,
) -> Option<(String, String, String)> {
    if !step.is_entity_call() {
        return None;
    }
    if step.input.iter().count() != 1 {
        return None;
    }
    let (parent_type, _) = step.input.iter().next()?;
    Some((
        step.service_name.0.clone(),
        parent_type.clone(),
        ENTITY_CONNECTOR_FIELD.to_string(),
    ))
}

/// List field + element type for connector split: prefers an explicit inline `... on Elem` after
/// [`Segment::List`], otherwise uses the field edge head (e.g. `Product` for `variants` on
/// `[Product]` without a fragment in the merge path).
pub fn list_field_and_element_type_for_connector_split(
    graph: &Graph,
    query_node: &QueryTreeNode,
    fetch_path: &MergePath,
) -> Option<(String, String)> {
    if let Some(t) = list_root_field_and_element_type_from_fetch_path(fetch_path) {
        return Some(t);
    }
    let s = &fetch_path.inner;
    let i = s.iter().position(|seg| matches!(seg, Segment::List))?;
    let list_field = match i.checked_sub(1).and_then(|j| s.get(j)) {
        Some(Segment::Field(name, _, _)) => name.field_name().to_string(),
        _ => return None,
    };
    let edge_ix = query_node.edge_from_parent?;
    let head_ix = graph.get_edge_head(&edge_ix).ok()?;
    let head_node = graph.node(head_ix).ok()?;
    let Node::SubgraphType(t) = head_node else {
        return None;
    };
    Some((list_field, t.name.to_string()))
}

/// After a list segment in `fetch_path`, returns the list field name and element concrete type.
pub fn list_root_field_and_element_type_from_fetch_path(
    fetch_path: &MergePath,
) -> Option<(String, String)> {
    let s = &fetch_path.inner;
    for (i, seg) in s.iter().enumerate() {
        if matches!(seg, Segment::List) {
            let list_field = match i.checked_sub(1).and_then(|j| s.get(j)) {
                Some(Segment::Field(name, _, _)) => name.field_name().to_string(),
                _ => continue,
            };
            let elem = s.iter().skip(i + 1).find_map(|seg| match seg {
                Segment::TypeCondition(types, _) => types.iter().next().cloned(),
                _ => None,
            })?;
            return Some((list_field, elem));
        }
    }
    None
}

fn parent_type_of_list_field(supergraph: &SupergraphState, fetch_path: &MergePath, list_field: &str) -> String {
    let Some(i) = fetch_path.inner.iter().position(|s| {
        matches!(s, Segment::Field(n, _, _) if n.field_name() == list_field)
    }) else {
        return supergraph.query_type.clone();
    };
    if i == 0 {
        return supergraph.query_type.clone();
    }
    match fetch_path.inner.get(i - 1) {
        Some(Segment::TypeCondition(types, _)) => types
            .iter()
            .next()
            .cloned()
            .unwrap_or_else(|| supergraph.query_type.clone()),
        _ => supergraph.query_type.clone(),
    }
}

/// Top-level field names a list `@connect` exposes on each element (from `selection`, first `{...}` block).
pub fn query_field_connector_list_field_coverage(
    supergraph: &SupergraphState,
    parent_type_name: &str,
    list_field_name: &str,
) -> Option<std::collections::HashSet<String>> {
    let def = supergraph.definitions.get(parent_type_name)?;
    let obj = match def {
        SupergraphDefinition::Object(o) => o,
        _ => return None,
    };
    let field = obj.fields.get(list_field_name)?;
    let jd = field
        .join_directives
        .iter()
        .find(|d| d.name == "connect")?;
    let args = jd.args.as_ref()?;
    let sel = args.get("selection")?.as_str()?;
    Some(parse_connector_list_top_level_field_names(sel))
}

fn parse_connector_list_top_level_field_names(selection: &str) -> std::collections::HashSet<String> {
    use std::collections::HashSet;
    let mut out = HashSet::new();
    let rest = selection.trim();
    let body = if let Some(idx) = rest.find('{') {
        &rest[idx + 1..]
    } else {
        rest
    };
    let end = body.find('}').unwrap_or(body.len());
    let inner = body[..end].trim();
    for token in inner.split_whitespace() {
        let t = token.trim();
        if t.is_empty() || t.starts_with('$') || t.contains('{') {
            continue;
        }
        let name = t.split(':').next().unwrap_or(t).trim();
        if !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_')
        {
            out.insert(name.to_string());
        }
    }
    out
}

/// When under a list whose root field has a `@connect` selection, fields not listed there need the
/// element type's `$this` connector (`__entity` book entry) — same split Apollo Router uses.
pub fn should_split_field_to_connector_entity_fetch(
    graph: &Graph,
    query_node: &QueryTreeNode,
    supergraph: &SupergraphState,
    connector_book: Option<&ConnectorPlanBook>,
    fetch_path: &MergePath,
    parent_fetch_subgraph: &crate::query_planner::state::supergraph_state::SubgraphName,
    field_name: &str,
) -> bool {
    let Some(book) = connector_book else {
        return false;
    };
    let Some((list_field, elem_type)) =
        list_field_and_element_type_for_connector_split(graph, query_node, fetch_path)
    else {
        return false;
    };
    let parent_ty = parent_type_of_list_field(supergraph, fetch_path, list_field.as_str());
    let Some(coverage) =
        query_field_connector_list_field_coverage(supergraph, &parent_ty, &list_field)
    else {
        return false;
    };
    if coverage.contains(field_name) {
        return false;
    }
    book.get(&ConnectorFetchKey {
        subgraph: parent_fetch_subgraph.0.clone(),
        parent_type: elem_type,
        field: ENTITY_CONNECTOR_FIELD.to_string(),
    })
    .is_some()
}

/// Federation `@key` fields as `_entities` input for `typename` on subgraph `subgraph_name`.
pub fn join_type_entity_key_selection<'a>(
    supergraph: &'a SupergraphState,
    subgraph_name: &str,
    typename: &str,
) -> Option<TypeAwareSelection<'a>> {
    let graph_id = supergraph
        .known_subgraphs
        .iter()
        .find(|(_, n)| n.as_str() == subgraph_name)?
        .0
        .clone();
    let def = supergraph.definitions.get(typename)?;
    let obj = match def {
        SupergraphDefinition::Object(o) => o,
        _ => return None,
    };
    let jt = obj
        .join_type
        .iter()
        .find(|j| j.graph_id == graph_id)?;
    let key_fieldset = jt.key.as_ref()?.trim();
    if key_fieldset.is_empty() {
        return None;
    }
    // Minimal: first field name token (supports `id` or `id organizationId` by taking first word).
    let key_name = key_fieldset
        .split(|c: char| c.is_whitespace() || c == '|')
        .find(|s| !s.is_empty())?
        .trim_matches(|c| c == '"' || c == '`' || c == '{' || c == '}');
    if key_name.is_empty() {
        return None;
    }
    let mut items = vec![SelectionItem::Field(FieldSelection::new_typename())];
    items.push(SelectionItem::Field(FieldSelection {
        name: key_name.to_string(),
        alias: None,
        selections: SelectionSet::default(),
        arguments: None,
        skip_if: None,
        include_if: None,
        omit_from_response: false,
    }));
    Some(TypeAwareSelection {
        type_name: obj.name.as_str(),
        selection_set: SelectionSet { items },
    })
}

/// For root fetches, returns `(parent_type, field_name)` when the subgraph operation is a single field.
pub fn root_connector_field_hint(
    step: &FetchStepData<MultiTypeFetchStep>,
) -> Option<(String, String)> {
    if step.kind != FetchStepKind::Root || step.is_entity_call() {
        return None;
    }
    let (parent_type, _) = step.input.iter().next()?;
    let selection_set = step.output.to_root_selection_set(parent_type);
    let first = selection_set.items.first()?;
    match first {
        SelectionItem::Field(f) => Some((parent_type.clone(), f.name.clone())),
        _ => None,
    }
}

#[cfg(test)]
mod connector_template_tests {
    use sonic_rs::json;

    use super::{split_connector_arg_path, ArgTemplate};

    #[test]
    fn arg_template_mixed_this_and_args() {
        let t = ArgTemplate::compile("/products/{$this.id}/{$args.flag}");
        let args = json!({"flag": "ok"});
        let this = json!({"id": "42"});
        assert_eq!(
            t.render(&args, Some(&this)).unwrap(),
            "/products/42/ok"
        );
    }

    #[test]
    fn split_arg_path_bracket_indices() {
        assert_eq!(
            split_connector_arg_path("items[0].id"),
            vec!["items", "0", "id"]
        );
    }

    #[test]
    fn arg_template_args_bracket_path() {
        let t = ArgTemplate::compile("{$args.items[0].id}");
        let args = json!({"items": [{"id": "x"}]});
        assert_eq!(t.render(&args, None).unwrap(), "x");
    }

    #[test]
    fn arg_template_batch_projection_comma_joins() {
        let t = ArgTemplate::compile("{$batch.id}");
        let args = json!({});
        let batch = json!([{"id": "1"}, {"id": "2"}]);
        assert_eq!(
            t.render_with_batch(&args, None, Some(&batch)).unwrap(),
            "1,2"
        );
    }

    #[test]
    fn arg_template_batch_whole_serializes_json() {
        let t = ArgTemplate::compile("{$batch}");
        let args = json!({});
        let batch = json!([{"id": "a"}]);
        assert_eq!(
            t.render_with_batch(&args, None, Some(&batch)).unwrap(),
            r#"[{"id":"a"}]"#
        );
    }
}
