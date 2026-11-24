use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::Duration;

use bytes::Bytes;
use graphql_tools::parser::parse_query;
use graphql_tools::parser::query::{Definition, OperationDefinition, Selection};
use graphql_tools::parser::schema::Value as GqlValue;
use crate::query_planner::connector_plan::{
    connector_json_scalar_as_string, ArgTemplate, ConnectQueryParams, ConnectorHttpMethod,
    ConnectorIsSuccess, ConnectorTransportPlan,
};
use http::header::HeaderName;
use http::{HeaderMap, HeaderValue, StatusCode, Uri, Version};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use sonic_rs::{json, JsonContainerTrait, JsonValueTrait, Value as SonicValue};

use super::json_selection;

use crate::executor::executors::error::SubgraphExecutorError;
use crate::executor::executors::http::HttpClient;
use crate::executor::response::subgraph_response::SubgraphResponse;

enum ConnectorHttpOutcome {
    Mapped(SonicValue),
    UpstreamError(SubgraphResponse<'static>),
}

pub async fn execute_connector_transport(
    plan: &ConnectorTransportPlan,
    subgraph_name: &str,
    document_str: &str,
    variables: Option<&HashMap<&str, &sonic_rs::Value>>,
    headers: HeaderMap,
    client_headers: Option<&HeaderMap>,
    http_client: &HttpClient,
    timeout: Option<Duration>,
) -> Result<SubgraphResponse<'static>, SubgraphExecutorError> {
    let _ = subgraph_name;
    let doc = parse_query::<String>(document_str).map_err(|e| {
        SubgraphExecutorError::ConnectorExecutionError(format!(
            "failed to parse subgraph operation for connectors: {e}"
        ))
    })?;

    let selection_set = first_operation_selection_set(&doc).ok_or_else(|| {
        SubgraphExecutorError::ConnectorExecutionError(
            "connector fetch: missing operation selection set".into(),
        )
    })?;

    let Some(Selection::Field(field)) = selection_set.items.first() else {
        return Err(SubgraphExecutorError::ConnectorExecutionError(
            "connector fetch: expected a single field in operation".into(),
        ));
    };

    let field_name: String = field.name.clone();
    let args_json = field_arguments_to_sonic(&field.arguments, variables)?;

    if field_name == "_entities" {
        if let (Some(batch_cfg), Some(vars)) = (&plan.connector_batch, variables) {
            if let Some(reps) = entity_representations_for_connector(vars) {
                if plan.uses_batch_variable() {
                    let mut mapped_rows: Vec<SonicValue> = Vec::new();
                    for chunk in reps.chunks(batch_cfg.max_size as usize) {
                        let batch_val = SonicValue::from(chunk.to_vec());
                        let args_full =
                            field_arguments_to_sonic(&field.arguments, variables)?;
                        match connector_execute_http_once(
                            plan,
                            &field_name,
                            &args_full,
                            None,
                            headers.clone(),
                            client_headers,
                            http_client,
                            timeout,
                            Some(&batch_val),
                        )
                        .await?
                        {
                            ConnectorHttpOutcome::Mapped(m) => match m.as_array() {
                                Some(arr) => {
                                    for x in arr.iter() {
                                        mapped_rows.push(x.clone());
                                    }
                                }
                                None => mapped_rows.push(m),
                            },
                            ConnectorHttpOutcome::UpstreamError(resp) => return Ok(resp),
                        }
                    }
                    let envelope = json!({ "data": { field_name: mapped_rows } });
                    let bytes = sonic_rs::to_vec(&envelope).map_err(|e| {
                        SubgraphExecutorError::ConnectorExecutionError(format!(
                            "connector: failed to serialize envelope: {e}"
                        ))
                    })?;
                    return SubgraphResponse::deserialize_from_bytes(Bytes::from(bytes), None);
                }
                if reps.len() > 1 {
                    if reps.len() > batch_cfg.max_size as usize {
                        return Err(SubgraphExecutorError::ConnectorExecutionError(format!(
                            "connector batch: {} representations exceed batch.maxSize ({})",
                            reps.len(),
                            batch_cfg.max_size
                        )));
                    }
                    let mut mapped_rows: Vec<SonicValue> = Vec::with_capacity(reps.len());
                    for rep in &reps {
                        let mut owned: HashMap<String, SonicValue> = HashMap::new();
                        for (k, v) in vars {
                            if *k == "representations" {
                                continue;
                            }
                            owned.insert((*k).to_string(), (*v).clone());
                        }
                        owned.insert("representations".into(), json!([rep.clone()]));
                        let ref_map: HashMap<&str, &SonicValue> =
                            owned.iter().map(|(k, v)| (k.as_str(), v)).collect();
                        let args_one =
                            field_arguments_to_sonic(&field.arguments, Some(&ref_map))?;
                        let this_one = Some(rep);
                        match connector_execute_http_once(
                            plan,
                            &field_name,
                            &args_one,
                            this_one,
                            headers.clone(),
                            client_headers,
                            http_client,
                            timeout,
                            None,
                        )
                        .await?
                        {
                            ConnectorHttpOutcome::Mapped(m) => mapped_rows.push(m),
                            ConnectorHttpOutcome::UpstreamError(resp) => return Ok(resp),
                        }
                    }
                    let envelope = json!({ "data": { field_name: mapped_rows } });
                    let bytes = sonic_rs::to_vec(&envelope).map_err(|e| {
                        SubgraphExecutorError::ConnectorExecutionError(format!(
                            "connector: failed to serialize envelope: {e}"
                        ))
                    })?;
                    return SubgraphResponse::deserialize_from_bytes(Bytes::from(bytes), None);
                }
            }
        }
    }

    let this_json = first_entity_this_value(field_name.as_str(), variables)?;
    match connector_execute_http_once(
        plan,
        &field_name,
        &args_json,
        this_json.as_ref(),
        headers,
        client_headers,
        http_client,
        timeout,
        None,
    )
    .await?
    {
        ConnectorHttpOutcome::Mapped(mapped) => {
            let envelope = json!({ "data": { field_name: mapped } });
            let bytes = sonic_rs::to_vec(&envelope).map_err(|e| {
                SubgraphExecutorError::ConnectorExecutionError(format!(
                    "connector: failed to serialize envelope: {e}"
                ))
            })?;
            SubgraphResponse::deserialize_from_bytes(Bytes::from(bytes), None)
        }
        ConnectorHttpOutcome::UpstreamError(resp) => Ok(resp),
    }
}

async fn connector_execute_http_once(
    plan: &ConnectorTransportPlan,
    field_name: &str,
    args_json: &SonicValue,
    this_json: Option<&SonicValue>,
    mut req_headers: HeaderMap,
    client_headers: Option<&HeaderMap>,
    http_client: &HttpClient,
    timeout: Option<Duration>,
    batch: Option<&SonicValue>,
) -> Result<ConnectorHttpOutcome, SubgraphExecutorError> {
    let path_rendered = plan
        .path
        .render_with_batch(args_json, this_json, batch)
        .map_err(SubgraphExecutorError::ConnectorExecutionError)?;
    let url = build_connector_request_url(plan, &path_rendered, args_json, this_json, batch)?;
    let url = append_connector_query_params(&url, plan, args_json, this_json, batch)?;

    let method = to_hyper_method(plan.method);

    req_headers.insert(
        http::header::ACCEPT,
        HeaderValue::from_static("application/json"),
    );
    apply_header_templates(
        &mut req_headers,
        &plan.source_headers,
        args_json,
        this_json,
        batch,
    )?;
    apply_header_propagation(
        &mut req_headers,
        client_headers,
        &plan.source_headers_propagate,
    )?;
    apply_header_templates(
        &mut req_headers,
        &plan.headers,
        args_json,
        this_json,
        batch,
    )?;
    apply_header_propagation(&mut req_headers, client_headers, &plan.headers_propagate)?;

    let body_bytes = build_request_body(
        plan,
        args_json,
        this_json,
        batch,
        &method,
        &req_headers,
    )?;
    if !body_bytes.is_empty() && !header_map_has_name(&req_headers, "content-type") {
        req_headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }

    let body = perform_http(http_client, method, &url, req_headers, body_bytes, timeout).await?;

    let status_u16 = body.status.as_u16();
    // Apollo expects the response body to be available to `isSuccess` / `errors.message` /
    // `errors.extensions` mapping expressions, so we attempt to parse it once and reuse the
    // value for both the success-decision step and selection mapping. Parse failures are
    // tolerated for the success-decision step (so an `isSuccess` of `false` still produces a
    // sensible error envelope) but propagated as a hard error if we end up needing the body
    // for the selection mapping.
    let parsed = parse_upstream_body(&body.body, body.content_type.as_deref());
    let body_for_decisions: SonicValue = match &parsed {
        Ok(v) => v.clone(),
        Err(_) => sonic_rs::json!(null),
    };
    let response_var = build_response_variable(&body.headers);
    if !connector_http_considered_success(
        &plan.is_success,
        body.status,
        &body_for_decisions,
        args_json,
        this_json,
        batch,
        Some(&response_var),
    ) {
        let default = format!("connector HTTP {url} returned {}", body.status);
        let message = render_connector_error_message(
            plan.connector_error_message.as_deref(),
            &body_for_decisions,
            status_u16,
            args_json,
            this_json,
            batch,
            Some(&response_var),
        )
        .unwrap_or(default);
        let extensions_extra = render_connector_error_extensions(
            plan.connector_error_extensions.as_deref(),
            &body_for_decisions,
            status_u16,
            args_json,
            this_json,
            batch,
            Some(&response_var),
        );
        let resp = subgraph_response_upstream_connector_error(
            field_name,
            message,
            status_u16,
            extensions_extra,
        )?;
        return Ok(ConnectorHttpOutcome::UpstreamError(resp));
    }

    let json = parsed.map_err(SubgraphExecutorError::ConnectorExecutionError)?;
    let mapped = map_upstream_json_to_connector_output(
        plan,
        &json,
        status_u16,
        args_json,
        this_json,
        batch,
    )?;
    Ok(ConnectorHttpOutcome::Mapped(mapped))
}

fn build_response_variable(headers: &HeaderMap) -> SonicValue {
    let mut header_obj = sonic_rs::Object::new();
    let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
    for (name, val) in headers.iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if let Ok(s) = val.to_str() {
            grouped.entry(lower).or_default().push(s.to_string());
        }
    }
    for (name, values) in grouped {
        let arr: Vec<SonicValue> = values.into_iter().map(|v| sonic_rs::json!(v)).collect();
        header_obj.insert(name.as_str(), SonicValue::from(arr));
    }
    let mut root = sonic_rs::Object::new();
    root.insert("headers", SonicValue::from(header_obj));
    SonicValue::from(root)
}

fn evaluate_is_success_expression(
    expr: &str,
    body: &SonicValue,
    status_u16: u16,
    args_json: &SonicValue,
    this_json: Option<&SonicValue>,
    batch: Option<&SonicValue>,
    response: Option<&SonicValue>,
) -> Option<bool> {
    let path = json_selection::parse_single_path(expr.trim()).ok()?;
    let ctx = json_selection::EvalCtx {
        args: args_json,
        this: this_json,
        batch,
        status: status_u16,
        selection_root: Some(body),
        at: None,
        response,
    };
    let v = json_selection::eval_path(Some(body), &path, &ctx)?;
    v.as_bool()
}

fn render_connector_error_message(
    expr: Option<&str>,
    body: &SonicValue,
    status_u16: u16,
    args_json: &SonicValue,
    this_json: Option<&SonicValue>,
    batch: Option<&SonicValue>,
    response: Option<&SonicValue>,
) -> Option<String> {
    let raw = expr?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = json_selection::parse_single_path(raw).ok()?;
    let ctx = json_selection::EvalCtx {
        args: args_json,
        this: this_json,
        batch,
        status: status_u16,
        selection_root: Some(body),
        at: None,
        response,
    };
    let v = json_selection::eval_path(Some(body), &path, &ctx)?;
    let s = v.as_str().map(|s| s.to_string()).or_else(|| {
        sonic_rs::to_string(&v).ok()
    })?;
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn render_connector_error_extensions(
    expr: Option<&str>,
    body: &SonicValue,
    status_u16: u16,
    args_json: &SonicValue,
    this_json: Option<&SonicValue>,
    batch: Option<&SonicValue>,
    response: Option<&SonicValue>,
) -> Option<SonicValue> {
    let raw = expr?.trim();
    if raw.is_empty() {
        return None;
    }
    // `extensions` accepts either a single mapping expression that yields an object (e.g.
    // `"$.error"`) or a multi-field selection like `"code: error.code\nstatus: $status"`.
    let ctx = json_selection::EvalCtx {
        args: args_json,
        this: this_json,
        batch,
        status: status_u16,
        selection_root: Some(body),
        at: None,
        response,
    };
    if let Ok(sel) = json_selection::parse_selection(raw) {
        if !sel.fields.is_empty()
            && sel.fields.iter().all(|f| !f.spread && !f.alias.is_empty())
        {
            if let Ok(v) = json_selection::apply_selection_to(body, &sel, &ctx) {
                return Some(v);
            }
        }
    }
    if let Ok(path) = json_selection::parse_single_path(raw) {
        if let Some(v) = json_selection::eval_path(Some(body), &path, &ctx) {
            if v.as_object().is_some() {
                return Some(v);
            }
        }
    }
    None
}

/// Non-empty `representations` array for `_entities` (any length ≥ 1).
fn entity_representations_for_connector(
    variables: &HashMap<&str, &SonicValue>,
) -> Option<Vec<SonicValue>> {
    let v = variables.get("representations").copied()?;
    let arr = v.as_array()?;
    if arr.is_empty() {
        return None;
    }
    Some(arr.iter().cloned().collect())
}

fn map_upstream_json_to_connector_output(
    plan: &ConnectorTransportPlan,
    json: &SonicValue,
    status_u16: u16,
    args_json: &SonicValue,
    this_json: Option<&SonicValue>,
    batch: Option<&SonicValue>,
) -> Result<SonicValue, SubgraphExecutorError> {
    let Some(b) = batch else {
        return apply_selection(
            json,
            &plan.selection,
            status_u16,
            args_json,
            this_json,
            None,
        );
    };
    let bn = b.as_array().map(|a| a.len()).unwrap_or(0);
    if bn == 0 {
        return apply_selection(
            json,
            &plan.selection,
            status_u16,
            args_json,
            this_json,
            Some(b),
        );
    }
    if let Some(up_arr) = json.as_array() {
        if up_arr.len() != bn {
            return Err(SubgraphExecutorError::ConnectorExecutionError(format!(
                "connector batch: upstream returned {} JSON values, expected {bn} (batch size)",
                up_arr.len()
            )));
        }
        let arr_b = b.as_array().expect("batch is array");
        let mut rows = Vec::with_capacity(up_arr.len());
        for (item, rep) in up_arr.iter().zip(arr_b.iter()) {
            rows.push(apply_selection(
                item,
                &plan.selection,
                status_u16,
                args_json,
                Some(rep),
                Some(b),
            )?);
        }
        Ok(SonicValue::from(rows))
    } else if bn == 1 {
        let arr_b = b.as_array().expect("batch is array");
        let single = arr_b.iter().next();
        apply_selection(
            json,
            &plan.selection,
            status_u16,
            args_json,
            single,
            Some(b),
        )
    } else {
        Err(SubgraphExecutorError::ConnectorExecutionError(
            "connector batch: expected upstream JSON array when batch has more than one item"
                .into(),
        ))
    }
}

fn to_hyper_method(m: ConnectorHttpMethod) -> http::Method {
    match m {
        ConnectorHttpMethod::Get => http::Method::GET,
        ConnectorHttpMethod::Post => http::Method::POST,
        ConnectorHttpMethod::Put => http::Method::PUT,
        ConnectorHttpMethod::Patch => http::Method::PATCH,
        ConnectorHttpMethod::Delete => http::Method::DELETE,
    }
}

fn first_entity_this_value(
    field_name: &str,
    variables: Option<&HashMap<&str, &sonic_rs::Value>>,
) -> Result<Option<SonicValue>, SubgraphExecutorError> {
    if field_name != "_entities" {
        return Ok(None);
    }
    let Some(vars) = variables else {
        return Ok(None);
    };
    for (k, v) in vars {
        if *k != "representations" {
            continue;
        }
        return Ok(v
            .as_array()
            .and_then(|a| a.first())
            .cloned());
    }
    Ok(None)
}

fn apply_header_templates(
    req_headers: &mut HeaderMap,
    headers: &[(String, ArgTemplate)],
    args: &SonicValue,
    this: Option<&SonicValue>,
    batch: Option<&SonicValue>,
) -> Result<(), SubgraphExecutorError> {
    for (name, tmpl) in headers {
        let expanded = tmpl
            .render_with_batch(args, this, batch)
            .map_err(SubgraphExecutorError::ConnectorExecutionError)?;
        let hname = HeaderName::from_bytes(name.as_bytes()).map_err(|e| {
            SubgraphExecutorError::ConnectorExecutionError(format!(
                "connector: invalid header name `{name}`: {e}"
            ))
        })?;
        let hval = HeaderValue::from_str(&expanded).map_err(|e| {
            SubgraphExecutorError::ConnectorExecutionError(format!(
                "connector: invalid header value for `{name}`: {e}"
            ))
        })?;
        req_headers.insert(hname, hval);
    }
    Ok(())
}

fn header_map_has_name(headers: &HeaderMap, needle: &str) -> bool {
    headers.keys().any(|k| k.as_str().eq_ignore_ascii_case(needle))
}

/// `headers: [{ name: "X", from: "Y" }]` (or `{ name: "X" }` shorthand) — copy the incoming
/// `from` header (case-insensitive) under the new `name` so it reaches the upstream connector.
/// Source-level entries run first so connect-level entries can override them.
///
/// Reads from the original client request headers (passed through `SubgraphExecutionRequest`)
/// so connector-level propagation works without depending on the router’s YAML header rules.
/// Falls back to the already-built subgraph header map if no client headers are available.
fn apply_header_propagation(
    req_headers: &mut HeaderMap,
    client_headers: Option<&HeaderMap>,
    propagate: &[(String, String)],
) -> Result<(), SubgraphExecutorError> {
    for (out_name, from_name) in propagate {
        let from_value: Option<HeaderValue> = client_headers
            .and_then(|m| {
                m.iter()
                    .find(|(k, _)| k.as_str().eq_ignore_ascii_case(from_name))
                    .map(|(_, v)| v.clone())
            })
            .or_else(|| {
                req_headers
                    .iter()
                    .find(|(k, _)| k.as_str().eq_ignore_ascii_case(from_name))
                    .map(|(_, v)| v.clone())
            });
        if let Some(v) = from_value {
            let hname = HeaderName::from_bytes(out_name.as_bytes()).map_err(|e| {
                SubgraphExecutorError::ConnectorExecutionError(format!(
                    "connector: invalid header name `{out_name}`: {e}"
                ))
            })?;
            req_headers.insert(hname, v);
        }
    }
    Ok(())
}

fn content_type_is_form_urlencoded(headers: &HeaderMap) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        })
}

fn build_request_body(
    plan: &ConnectorTransportPlan,
    args: &SonicValue,
    this: Option<&SonicValue>,
    batch: Option<&SonicValue>,
    method: &http::Method,
    headers: &HeaderMap,
) -> Result<Vec<u8>, SubgraphExecutorError> {
    let Some(tmpl) = plan.body.as_ref() else {
        return Ok(Vec::new());
    };
    let expanded = tmpl
        .render_with_batch(args, this, batch)
        .map_err(SubgraphExecutorError::ConnectorExecutionError)?;
    if matches!(
        method,
        &http::Method::GET | &http::Method::HEAD | &http::Method::TRACE
    ) && !expanded.is_empty()
    {
        return Err(SubgraphExecutorError::ConnectorExecutionError(
            "connector: http.body is not supported with GET".into(),
        ));
    }
    if plan.form_urlencoded || content_type_is_form_urlencoded(headers) {
        return encode_form_urlencoded_body(&expanded);
    }
    Ok(expanded.into_bytes())
}

fn encode_form_urlencoded_body(expanded: &str) -> Result<Vec<u8>, SubgraphExecutorError> {
    let v: SonicValue = sonic_rs::from_str(expanded).map_err(|e| {
        SubgraphExecutorError::ConnectorExecutionError(format!(
            "connector: form body must be JSON after template expansion: {e}"
        ))
    })?;
    let obj = v.as_object().ok_or_else(|| {
        SubgraphExecutorError::ConnectorExecutionError(
            "connector: form body JSON must be an object at the root".into(),
        )
    })?;
    let mut pairs = Vec::new();
    for (k, val) in obj.iter() {
        encode_form_pairs(k, val, &mut pairs)?;
    }
    let encoded = pairs.join("&");
    Ok(encoded.into_bytes())
}

fn encode_form_pairs(
    prefix: &str,
    val: &SonicValue,
    out: &mut Vec<String>,
) -> Result<(), SubgraphExecutorError> {
    if val.is_null() {
        return Ok(());
    }
    if let Some(b) = val.as_bool() {
        out.push(format!(
            "{}={}",
            urlencode_key(prefix)?,
            if b { "true" } else { "false" }
        ));
        return Ok(());
    }
    if let Some(i) = val.as_i64() {
        out.push(format!("{}={}", urlencode_key(prefix)?, i));
        return Ok(());
    }
    if let Some(u) = val.as_u64() {
        out.push(format!("{}={}", urlencode_key(prefix)?, u));
        return Ok(());
    }
    if let Some(f) = val.as_f64() {
        out.push(format!("{}={}", urlencode_key(prefix)?, f));
        return Ok(());
    }
    if let Some(s) = val.as_str() {
        out.push(format!(
            "{}={}",
            urlencode_key(prefix)?,
            urlencode_form_value(s)
        ));
        return Ok(());
    }
    if let Some(items) = val.as_array() {
        for (i, item) in items.iter().enumerate() {
            let p = format!("{prefix}[{i}]");
            encode_form_pairs(&p, item, out)?;
        }
        return Ok(());
    }
    if let Some(map) = val.as_object() {
        for (k, v) in map.iter() {
            let p = format!("{prefix}[{k}]");
            encode_form_pairs(&p, v, out)?;
        }
        return Ok(());
    }
    Err(SubgraphExecutorError::ConnectorExecutionError(format!(
        "connector: unsupported JSON value in form body at `{prefix}`"
    )))
}

fn urlencode_key(s: &str) -> Result<String, SubgraphExecutorError> {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'[' | b']' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    Ok(out)
}

fn urlencode_form_value(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        match ch {
            ' ' => out.push('+'),
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' | '~' => out.push(ch),
            _ => {
                let mut buf = [0u8; 4];
                for unit in ch.encode_utf8(&mut buf).as_bytes() {
                    out.push_str(&format!("%{:02X}", unit));
                }
            }
        }
    }
    out
}

fn first_operation_selection_set<'a>(
    doc: &'a graphql_tools::parser::query::Document<'a, String>,
) -> Option<&'a graphql_tools::parser::query::SelectionSet<'a, String>> {
    for def in &doc.definitions {
        if let Definition::Operation(op) = def {
            return match op {
                OperationDefinition::SelectionSet(ss) => Some(ss),
                OperationDefinition::Query(q) => Some(&q.selection_set),
                OperationDefinition::Mutation(m) => Some(&m.selection_set),
                OperationDefinition::Subscription(s) => Some(&s.selection_set),
            };
        }
    }
    None
}

fn field_arguments_to_sonic(
    args: &[(String, GqlValue<'_, String>)],
    variables: Option<&HashMap<&str, &sonic_rs::Value>>,
) -> Result<SonicValue, SubgraphExecutorError> {
    let mut obj = sonic_rs::Object::new();
    for (name, v) in args {
        obj.insert(name.as_str(), gql_value_to_sonic(v, variables)?);
    }
    Ok(SonicValue::from(obj))
}

fn gql_value_to_sonic(
    v: &GqlValue<'_, String>,
    variables: Option<&HashMap<&str, &sonic_rs::Value>>,
) -> Result<SonicValue, SubgraphExecutorError> {
    Ok(match v {
        GqlValue::Variable(var) => variables
            .and_then(|m| m.get(var.as_str()))
            .map(|x| (*x).clone())
            .ok_or_else(|| {
                SubgraphExecutorError::ConnectorExecutionError(format!(
                    "missing variable ${var} for connector URL/body"
                ))
            })?,
        GqlValue::Int(n) => json!(n.as_i64().unwrap_or(0)),
        GqlValue::Float(f) => json!(*f),
        GqlValue::String(s) => json!(s.clone()),
        GqlValue::Boolean(b) => json!(*b),
        GqlValue::Null => json!(null),
        GqlValue::Enum(e) => json!(e.clone()),
        GqlValue::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                out.push(gql_value_to_sonic(it, variables)?);
            }
            SonicValue::from(out)
        }
        GqlValue::Object(map) => {
            let mut m = sonic_rs::Object::new();
            for (k, val) in map {
                m.insert(k.as_str(), gql_value_to_sonic(val, variables)?);
            }
            SonicValue::from(m)
        }
    })
}

fn connector_upstream_body_is_empty_json(body: &[u8]) -> bool {
    body.is_empty()
        || body
            .iter()
            .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
}

fn append_raw_query_fragment(url: &str, fragment: &str) -> String {
    if fragment.is_empty() {
        return url.to_string();
    }
    if url.contains('?') {
        format!("{url}&{fragment}")
    } else {
        format!("{url}?{fragment}")
    }
}

fn query_pct_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' | '~' => out.push(ch),
            _ => {
                let mut buf = [0u8; 4];
                for unit in ch.encode_utf8(&mut buf).as_bytes() {
                    let _ = write!(out, "%{:02X}", unit);
                }
            }
        }
    }
    out
}

fn encode_query_param_templates(
    pairs: &[(String, ArgTemplate)],
    args: &SonicValue,
    this: Option<&SonicValue>,
    batch: Option<&SonicValue>,
) -> Result<String, SubgraphExecutorError> {
    let mut parts: Vec<String> = Vec::new();
    for (k, tmpl) in pairs {
        let v = tmpl
            .render_with_batch(args, this, batch)
            .map_err(SubgraphExecutorError::ConnectorExecutionError)?;
        if v.is_empty() {
            continue;
        }
        parts.push(format!(
            "{}={}",
            query_pct_encode_component(k),
            query_pct_encode_component(&v)
        ));
    }
    parts.sort_unstable();
    Ok(parts.join("&"))
}

fn encode_args_object_as_query_string(args: &SonicValue) -> Result<String, SubgraphExecutorError> {
    let Some(obj) = args.as_object() else {
        return Err(SubgraphExecutorError::ConnectorExecutionError(
            "connector queryParams \"$args\": expected GraphQL arguments object".into(),
        ));
    };
    let mut parts: Vec<String> = Vec::new();
    for (k, v) in obj.iter() {
        if v.is_null() {
            continue;
        }
        let ek = query_pct_encode_component(k.as_ref());
        if let Some(items) = v.as_array() {
            for it in items.iter() {
                if it.is_null() {
                    continue;
                }
                if it.as_object().is_some() || it.as_array().is_some() {
                    return Err(SubgraphExecutorError::ConnectorExecutionError(format!(
                        "connector queryParams \"$args\": array element for `{k}` must be scalar"
                    )));
                }
                parts.push(format!(
                    "{}={}",
                    ek,
                    query_pct_encode_component(&connector_json_scalar_as_string(it))
                ));
            }
        } else {
            if v.as_object().is_some() {
                return Err(SubgraphExecutorError::ConnectorExecutionError(format!(
                    "connector queryParams \"$args\": argument `{k}` must be scalar or array of scalars"
                )));
            }
            parts.push(format!(
                "{}={}",
                ek,
                query_pct_encode_component(&connector_json_scalar_as_string(v))
            ));
        }
    }
    parts.sort_unstable();
    Ok(parts.join("&"))
}

fn append_connector_query_params(
    url: &str,
    plan: &ConnectorTransportPlan,
    args: &SonicValue,
    this: Option<&SonicValue>,
    batch: Option<&SonicValue>,
) -> Result<String, SubgraphExecutorError> {
    let mut u = url.to_string();
    let src_q = encode_query_param_templates(
        &plan.source_query_param_templates,
        args,
        this,
        batch,
    )?;
    if !src_q.is_empty() {
        u = append_raw_query_fragment(&u, &src_q);
    }
    let conn_q = match &plan.connect_query_params {
        ConnectQueryParams::None => String::new(),
        ConnectQueryParams::SpreadFieldArgs => encode_args_object_as_query_string(args)?,
        ConnectQueryParams::KeyValueTemplates(pairs) => {
            encode_query_param_templates(pairs, args, this, batch)?
        }
    };
    if !conn_q.is_empty() {
        u = append_raw_query_fragment(&u, &conn_q);
    }
    Ok(u)
}

fn append_url_path_segment(base: &str, seg: &str) -> String {
    let seg = seg.trim();
    if seg.is_empty() {
        return base.to_string();
    }
    if seg.starts_with("http://") || seg.starts_with("https://") {
        return seg.to_string();
    }
    join_base_url_path(base, seg)
}

fn build_connector_request_url(
    plan: &ConnectorTransportPlan,
    path_rendered: &str,
    args: &SonicValue,
    this: Option<&SonicValue>,
    batch: Option<&SonicValue>,
) -> Result<String, SubgraphExecutorError> {
    if plan.source_path_segments.is_empty() && plan.connect_path_segments.is_empty() {
        return build_http_url(&plan.base_url, path_rendered);
    }
    let base = plan.base_url.trim_end_matches('/').to_string();
    if base.is_empty()
        && !path_rendered.starts_with("http://")
        && !path_rendered.starts_with("https://")
    {
        return Err(SubgraphExecutorError::ConnectorExecutionError(
            "@connect without source must use absolute http(s) URL template when using http.path segments"
                .into(),
        ));
    }
    let mut url = base;
    for seg in &plan.source_path_segments {
        let s = seg
            .render_with_batch(args, this, batch)
            .map_err(SubgraphExecutorError::ConnectorExecutionError)?;
        url = append_url_path_segment(&url, &s);
    }
    let main = path_rendered.trim();
    if main.starts_with("http://") || main.starts_with("https://") {
        url = main.to_string();
    } else if !main.is_empty() {
        url = append_url_path_segment(&url, main);
    }
    for seg in &plan.connect_path_segments {
        let s = seg
            .render_with_batch(args, this, batch)
            .map_err(SubgraphExecutorError::ConnectorExecutionError)?;
        url = append_url_path_segment(&url, &s);
    }
    Ok(url)
}

fn connector_http_considered_success(
    policy: &ConnectorIsSuccess,
    status: StatusCode,
    body: &SonicValue,
    args_json: &SonicValue,
    this_json: Option<&SonicValue>,
    batch: Option<&SonicValue>,
    response: Option<&SonicValue>,
) -> bool {
    match policy {
        ConnectorIsSuccess::Http2xx => status.is_success(),
        ConnectorIsSuccess::Always => true,
        ConnectorIsSuccess::StatusCodes(codes) => codes.contains(&status.as_u16()),
        ConnectorIsSuccess::Expression(expr) => evaluate_is_success_expression(
            expr,
            body,
            status.as_u16(),
            args_json,
            this_json,
            batch,
            response,
        )
        .unwrap_or_else(|| status.is_success()),
    }
}

/// Builds the GraphQL error envelope returned to the planner when the upstream HTTP call is
/// considered unsuccessful. The shape mirrors Apollo Connectors' default error contract:
///
/// ```json
/// {
///   "extensions": {
///     "code": "CONNECTOR_FETCH",
///     "http": { "status": <u16> }
///   }
/// }
/// ```
///
/// User-supplied `errors.extensions` mappings are merged into this object (top-level keys from
/// the user expression overwrite defaults; the built-in `http` / `connector` blocks remain so
/// observability is preserved).
fn subgraph_response_upstream_connector_error(
    field_name: &str,
    message: String,
    http_status: u16,
    extensions_extra: Option<SonicValue>,
) -> Result<SubgraphResponse<'static>, SubgraphExecutorError> {
    let mut extensions = serde_json::Map::new();
    extensions.insert(
        "code".to_string(),
        serde_json::Value::String("CONNECTOR_FETCH".to_string()),
    );
    extensions.insert(
        "http".to_string(),
        serde_json::json!({ "status": http_status }),
    );
    if let Some(extra) = extensions_extra {
        if let Some(obj) = extra.as_object() {
            for (k, v) in obj.iter() {
                let key: String = AsRef::<str>::as_ref(k).to_string();
                let value: serde_json::Value = serde_json::from_str(
                    &sonic_rs::to_string(v).unwrap_or_else(|_| "null".to_string()),
                )
                .unwrap_or(serde_json::Value::Null);
                extensions.insert(key, value);
            }
        }
    }
    let envelope = serde_json::json!({
        "data": { field_name: serde_json::Value::Null },
        "errors": [{
            "message": message,
            "extensions": serde_json::Value::Object(extensions),
        }]
    });
    let bytes = Bytes::from(serde_json::to_vec(&envelope).map_err(|e| {
        SubgraphExecutorError::ConnectorExecutionError(format!(
            "connector: failed to serialize GraphQL error envelope: {e}"
        ))
    })?);
    SubgraphResponse::deserialize_from_bytes(bytes, None)
}

fn build_http_url(base: &str, path_rendered: &str) -> Result<String, SubgraphExecutorError> {
    let full = if path_rendered.starts_with("http://") || path_rendered.starts_with("https://") {
        path_rendered.to_string()
    } else if base.is_empty() {
        return Err(SubgraphExecutorError::ConnectorExecutionError(
            "@connect without source must use absolute http(s) URL template".into(),
        ));
    } else {
        join_base_url_path(base, path_rendered)
    };
    Ok(full)
}

fn join_base_url_path(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    if path.starts_with("http://") || path.starts_with("https://") {
        return path.to_string();
    }
    let path = path.trim_start_matches('/');
    format!("{base}/{path}")
}

fn apply_selection(
    root: &SonicValue,
    selection: &str,
    http_status: u16,
    args_json: &SonicValue,
    this_json: Option<&SonicValue>,
    batch: Option<&SonicValue>,
) -> Result<SonicValue, SubgraphExecutorError> {
    let trimmed = selection.trim();
    if trimmed.is_empty() {
        return Err(SubgraphExecutorError::ConnectorExecutionError(
            "connector selection is empty".into(),
        ));
    }
    let ctx = json_selection::EvalCtx {
        args: args_json,
        this: this_json,
        batch,
        status: http_status,
        selection_root: Some(root),
        at: None,
        response: None,
    };
    if let Ok(path) = json_selection::parse_single_path(trimmed) {
        if path_is_scalar_root(&path) {
            if let Some(v) = json_selection::eval_path(Some(root), &path, &ctx) {
                return Ok(v);
            }
            return Err(SubgraphExecutorError::ConnectorExecutionError(
                "connector selection did not match any path in the API response".into(),
            ));
        }
    }
    let sel = json_selection::parse_selection(trimmed).map_err(|e| {
        SubgraphExecutorError::ConnectorExecutionError(format!(
            "connector: failed to parse selection: {}",
            e.0
        ))
    })?;
    if sel.fields.is_empty() {
        return Err(SubgraphExecutorError::ConnectorExecutionError(
            "connector selection has no fields".into(),
        ));
    }
    // Apollo's PathSelection: `$.results { sub }` (or any non-key head) expands to the path's
    // value re-mapped through `sub`, *without* wrapping it in an object. Detect it here so list
    // connectors (`$.results { ... }`) can return arrays as their response root.
    if sel.fields.len() == 1
        && !sel.fields[0].spread
        && matches!(
            sel.fields[0].path.head,
            json_selection::Head::Root
                | json_selection::Head::At
                | json_selection::Head::ArgsRoot
                | json_selection::Head::ThisRoot
                | json_selection::Head::BatchRoot
                | json_selection::Head::ResponseRoot
                | json_selection::Head::Status
                | json_selection::Head::Lit(_)
        )
    {
        let f = &sel.fields[0];
        return json_selection::apply_path_selection(root, &f.path, f.sub.as_ref(), &ctx).map_err(
            |e| {
                SubgraphExecutorError::ConnectorExecutionError(format!(
                    "connector: selection failed: {e}"
                ))
            },
        );
    }
    json_selection::apply_selection_to(root, &sel, &ctx).map_err(|e| {
        SubgraphExecutorError::ConnectorExecutionError(format!("connector: selection failed: {e}"))
    })
}

/// Scalar root selections never carry a GraphQL alias; only non-key heads or single-step paths
/// (typically status / literal / variable refs / `$.foo`) qualify so that `id name` etc. still
/// goes through the named-selection path and renders as an object.
fn path_is_scalar_root(p: &json_selection::Path) -> bool {
    use json_selection::{Head, Step};
    match &p.head {
        Head::Status | Head::Lit(_) => true,
        Head::Root | Head::ArgsRoot | Head::ThisRoot | Head::BatchRoot | Head::ResponseRoot | Head::At => true,
        Head::Key(_) => p
            .steps
            .iter()
            .any(|s| matches!(s, Step::Method(_, _))),
    }
}

struct HttpBodyResult {
    status: StatusCode,
    body: Vec<u8>,
    content_type: Option<String>,
    headers: HeaderMap,
}

/// Decode the upstream body into a `sonic_rs::Value` for selection mapping. JSON-ish content
/// types are parsed as JSON (with empty-body shortcut). Non-JSON bodies (`text/*`,
/// `application/octet-stream`, etc.) are wrapped as a JSON string so selection mapping can still
/// reference them through `$`, `$->parseInt`, `$->trim`, etc.
fn parse_upstream_body(bytes: &[u8], content_type: Option<&str>) -> Result<SonicValue, String> {
    let ct_lower = content_type.map(|s| s.trim().to_ascii_lowercase());
    let is_json_ct = ct_lower
        .as_deref()
        .map(|ct| ct.starts_with("application/json") || ct.contains("+json"))
        .unwrap_or(true);
    if is_json_ct {
        return match sonic_rs::from_slice::<SonicValue>(bytes) {
            Ok(v) => Ok(v),
            Err(_) if connector_upstream_body_is_empty_json(bytes) => Ok(json!({})),
            Err(e) => Err(format!("connector: invalid JSON from upstream: {e}")),
        };
    }
    if bytes.is_empty() {
        return Ok(json!(""));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|e| format!("connector: non-UTF-8 body for content-type {ct_lower:?}: {e}"))?;
    Ok(json!(text.to_string()))
}

async fn perform_http(
    http_client: &HttpClient,
    method: http::Method,
    url: &str,
    headers: HeaderMap,
    body: Vec<u8>,
    timeout: Option<Duration>,
) -> Result<HttpBodyResult, SubgraphExecutorError> {
    let uri: Uri = url.parse().map_err(|e| {
        SubgraphExecutorError::ConnectorExecutionError(format!("invalid connector URL {url}: {e}"))
    })?;

    let mut req = hyper::Request::builder()
        .method(method)
        .uri(uri)
        .version(Version::HTTP_11)
        .body(Full::new(Bytes::from(body)))?;

    *req.headers_mut() = headers;

    let fut = async {
        let res = http_client.request(req).await?;
        let (parts, incoming) = res.into_parts();
        let content_type = parts
            .headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let body = read_body(incoming).await?;
        Ok::<_, SubgraphExecutorError>(HttpBodyResult {
            status: parts.status,
            body,
            content_type,
            headers: parts.headers,
        })
    };

    if let Some(t) = timeout {
        tokio::time::timeout(t, fut)
            .await
            .map_err(SubgraphExecutorError::from)?
    } else {
        fut.await
    }
}

async fn read_body(incoming: Incoming) -> Result<Vec<u8>, SubgraphExecutorError> {
    let bytes = incoming
        .collect()
        .await
        .map_err(SubgraphExecutorError::ResponseFailure)?
        .to_bytes();
    Ok(bytes.to_vec())
}
