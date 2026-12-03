//! MCP (Model Context Protocol) server for AI agents.
//!
//! Streamable HTTP, stateless, plain JSON responses. A tool call becomes a GraphQL request
//! and goes through the same pipeline as every other request, so JWT, authorization,
//! demand control, plugins and usage reporting all apply as usual.

mod explore;
pub mod front_matter;
mod json_schema;
mod scopes;
mod tools;

use std::{collections::BTreeMap, sync::Arc, time::Instant};

use hive_console_sdk::{
    expressions::lib::{ExecutableProgram, ToVrlValue},
    persisted_documents::PersistedDocumentsManager,
};
use http::{header::CONTENT_TYPE, Method};
use ntex::{
    http::body::{Body, ResponseBody},
    web::{self, HttpRequest},
};
use serde_json::{json, Map, Value};
use tracing::{debug, error, info, warn};

use crate::{
    config::{
        mcp::{McpAuthConfig, McpConfig, McpHiveSource, McpOperationsSource},
        persisted_documents::PersistedDocumentsHiveStorageConfig,
    },
    consts::ROUTER_VERSION,
    executor::{
        execution::client_request_details::ntex_header_map_to_vrl_value,
        headers::response::ResponseHeaderSink,
        plugin_context::{PluginContext, PluginRequestState},
        plugins::hooks::on_graphql_params::GraphQLParams,
        request_context::RequestContextExt,
    },
    jwt::{
        context::{Audience, JwtRequestContext},
        errors::JwtError,
    },
    pipeline::{
        error::handle_pipeline_error,
        header::{ResponseMode, SingleContentType},
        operation::{execute_operation, OperationOutcome, OperationRequest, Transport},
        persisted_documents::resolve::hive::build_manager,
        usage_reporting,
    },
    schema_state::SelectedSupergraph,
    shared_state::{RouterSharedState, SharedRouterResponse},
    telemetry::traces::spans::graphql::GraphQLOperationSpan,
    vrl::expressions::{VrlProgram, VrlValue},
    RouterAppState,
};

use tools::{BuildContext, LoadedSource, Tool, ToolSet};

const LOG_TARGET: &str = "hive_router::mcp";

/// Protocol versions we speak, newest first. A client asking for one of them gets it back,
/// anyone else gets the newest.
const PROTOCOL_VERSIONS: &[&str] = &["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"];

pub struct McpRuntime {
    config: &'static McpConfig,
    state: tokio::sync::Mutex<State>,
}

struct State {
    last_poll: Option<Instant>,
    sources: Vec<LoadedSource>,
    /// Bumped whenever a source's content changes.
    generation: u64,
    /// The tools built for one supergraph (`cache_id`) and one `generation`.
    built: Option<(u64, u64, Arc<ToolSet>)>,
}

impl McpRuntime {
    /// `None` when MCP is off. `jwt_enabled`: whether the router validates tokens at all.
    pub fn new(config: &'static McpConfig, jwt_enabled: bool) -> Result<Option<Self>, String> {
        if !config.enabled {
            return Ok(None);
        }
        // advertising OAuth while letting anyone in would be worse than no auth at all
        if config.auth.is_some() && !jwt_enabled {
            return Err(
                "mcp.auth needs jwt to be enabled, it only tells clients where to log in, the jwt config checks the tokens"
                    .to_string(),
            );
        }
        let sources = config
            .operations
            .iter()
            .map(|source| {
                let cdn = match source {
                    McpOperationsSource::Hive(hive) => Some(hive_cdn(hive)?),
                    _ => None,
                };
                Ok(LoadedSource {
                    config: source.clone(),
                    cdn,
                    hash: 0,
                    current: Arc::new(Vec::new()),
                    last_good: None,
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(Some(Self {
            config,
            state: tokio::sync::Mutex::new(State {
                last_poll: None,
                sources,
                generation: 0,
                built: None,
            }),
        }))
    }

    pub fn path(&self) -> &str {
        &self.config.path
    }

    /// The tools for this supergraph. Sources are re-read once `poll_interval` passed, tools
    /// are rebuilt when a source or the supergraph changed.
    // ponytail: one cached tool set, so several supergraphs taking turns rebuild each time.
    // A small map keyed by supergraph would fix it if that ever matters.
    async fn tools(
        &self,
        supergraph: &SelectedSupergraph,
        shared: &RouterSharedState,
    ) -> Arc<ToolSet> {
        let mut state = self.state.lock().await;

        let poll_due = state
            .last_poll
            .is_none_or(|at| at.elapsed() >= self.config.poll_interval);
        if poll_due {
            state.last_poll = Some(Instant::now());
            if reload_sources(&mut state.sources).await {
                state.generation += 1;
            }
        }

        let cache_id = supergraph.snapshot.cache_id;
        let generation = state.generation;
        if let Some((id, gen, tools)) = &state.built {
            if *id == cache_id && *gen == generation {
                return tools.clone();
            }
        }

        let schema = &supergraph.snapshot.planner.consumer_schema.document;
        let ctx = BuildContext {
            schema,
            types: json_schema::type_map(schema),
            validation_plan: &shared.validation_plan,
        };
        let tool_set = Arc::new(tools::build_tool_set(&ctx, &mut state.sources));
        info!(target: LOG_TARGET, tools = tool_set.tools().len(), "mcp tools are ready");
        state.built = Some((cache_id, generation, tool_set.clone()));
        tool_set
    }
}

/// The CDN client of a `hive` source, from its own endpoint and key or `HIVE_CDN_ENDPOINT` /
/// `HIVE_CDN_KEY`.
fn hive_cdn(source: &McpHiveSource) -> Result<PersistedDocumentsManager, String> {
    let mut config: PersistedDocumentsHiveStorageConfig =
        serde_json::from_value(json!({})).expect("every field has a default");
    config.endpoint = source.endpoint.clone();
    config.key = source.key.clone();
    build_manager(&config).map_err(|err| {
        format!(
            "mcp hive source ({}@{}): set endpoint and key on it, or HIVE_CDN_ENDPOINT / HIVE_CDN_KEY: {err}",
            source.app, source.version
        )
    })
}

/// Re-reads every source, returns whether anything changed. A source that can't be read keeps
/// what it had.
async fn reload_sources(sources: &mut [LoadedSource]) -> bool {
    let mut changed = false;
    for source in sources.iter_mut() {
        let documents = match source.read().await {
            Ok(documents) => documents,
            Err(err) => {
                error!(target: LOG_TARGET, "{err}, keeping what was loaded before");
                continue;
            }
        };
        let hash = tools::hash_documents(&documents);
        if hash == source.hash {
            continue;
        }
        source.hash = hash;
        source.current = Arc::new(documents);
        changed = true;
    }
    changed
}

/// `POST /mcp`
pub async fn mcp_handler(
    state: &RouterAppState,
    _: (),
    req: HttpRequest,
    payload: web::types::Payload,
) -> web::HttpResponse {
    let shared = &state.shared;
    let Some(mcp) = shared.mcp.as_ref() else {
        return web::HttpResponse::NotFound().into();
    };

    // stateless: no server-sent stream to open and no session to end
    if req.method() != Method::POST {
        return web::HttpResponse::MethodNotAllowed()
            .header(http::header::ALLOW, "POST")
            .take()
            .into();
    }

    let jwt = match authenticate(shared, &req).await {
        Ok(jwt) => jwt,
        Err(response) => return response,
    };

    let limits = &shared.router_config;
    let body = match crate::http_utils::body::read_body_stream(
        &req,
        payload,
        limits.limits.max_request_body_size.to_bytes() as usize,
        limits.traffic_shaping.router.body_read_timeout,
        None,
    )
    .await
    {
        Ok(body) => body,
        Err(err) => {
            return web::HttpResponse::PayloadTooLarge()
                .header(CONTENT_TYPE, "text/plain")
                .body(err.to_string())
        }
    };

    let message: Value = match serde_json::from_slice(&body) {
        Ok(message) => message,
        Err(err) => {
            return json_response(rpc_error(
                Value::Null,
                -32700,
                &format!("parse error: {err}"),
            ))
        }
    };
    let Some(object) = message.as_object() else {
        // batches left the spec in 2025-06-18
        return json_response(rpc_error(
            Value::Null,
            -32600,
            "expected a single JSON-RPC request",
        ));
    };

    let method = object
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    let Some(id) = object.get("id").cloned() else {
        // a notification (or a response to us, we never ask anything): nothing to answer
        return web::HttpResponse::Accepted().into();
    };

    debug!(target: LOG_TARGET, method, "mcp request");
    let ctx = CallContext {
        req: &req,
        app: state,
        mcp,
        jwt: &jwt,
        scope_challenge: Default::default(),
    };
    let result = match method {
        "initialize" => Ok(initialize(mcp.config, &params)),
        "ping" => Ok(json!({})),
        "tools/list" => ctx.list_tools().await,
        "tools/call" => ctx.call_tool(&params).await,
        _ => Err((-32601, format!("method not found: {method}"))),
    };

    if let Some(scope) = ctx.scope_challenge.take() {
        return challenge(shared, Challenge::InsufficientScope(scope));
    }

    json_response(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => rpc_error(id, code, &message),
    })
}

fn initialize(config: &McpConfig, params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    let version = requested
        .filter(|v| PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    let mut result = json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "hive-router", "version": ROUTER_VERSION },
    });
    if let Some(instructions) = &config.instructions {
        result["instructions"] = instructions.clone().into();
    }
    result
}

/// What the request's token says, for `inject` and the explore tools.
enum Jwt {
    Authenticated(JwtRequestContext),
    Unauthenticated,
}

/// Validates the token when JWT is set up. A client without a valid one gets a 401 that tells
/// it where to log in (RFC 9728), which is how MCP clients start their OAuth flow.
async fn authenticate(
    shared: &RouterSharedState,
    req: &HttpRequest,
) -> Result<Jwt, web::HttpResponse> {
    // with `mcp.auth` the router told clients to log in, so a token is required here even when
    // `jwt.require_authentication` lets plain GraphQL requests in without one
    let token_required = shared
        .mcp
        .as_ref()
        .is_some_and(|mcp| mcp.config.auth.is_some());
    let Some(jwt_runtime) = shared.jwt_auth_runtime.as_ref() else {
        // startup refuses `mcp.auth` without jwt, this is only the no-auth setup
        return Ok(Jwt::Unauthenticated);
    };
    match jwt_runtime
        .validate_headers(req.headers(), &shared.jwt_claims_cache)
        .await
    {
        Ok(Some(context)) => match shared.mcp.as_ref().and_then(|mcp| mcp.config.auth.as_ref()) {
            // MCP clients ask for tokens issued to this resource (RFC 8707), a token for another
            // API of the same issuer doesn't get in
            Some(auth) if !issued_for(&context, &auth.resource) => {
                debug!(target: LOG_TARGET, "mcp request rejected, token not issued for this resource");
                Err(challenge(shared, Challenge::InvalidToken))
            }
            _ => Ok(Jwt::Authenticated(context)),
        },
        Ok(None) if token_required => {
            debug!(target: LOG_TARGET, "mcp request rejected, no token");
            Err(challenge(shared, Challenge::Login))
        }
        Ok(None) => Ok(Jwt::Unauthenticated),
        Err(err) => {
            debug!(target: LOG_TARGET, error = %err, "mcp request rejected, bad or missing token");
            // no token at all gets the plain challenge, RFC 6750 has no error code for it
            let kind = match err {
                JwtError::LookupFailed(_) => Challenge::Login,
                _ => Challenge::InvalidToken,
            };
            Err(challenge(shared, kind))
        }
    }
}

/// Whether the token's `aud` names the resource. Trailing slashes don't count.
fn issued_for(context: &JwtRequestContext, resource: &str) -> bool {
    let resource = resource.trim_end_matches('/');
    let matches = |aud: &String| aud.trim_end_matches('/') == resource;
    match &context.token_payload.claims.aud {
        Some(Audience::Single(aud)) => matches(aud),
        Some(Audience::Multiple(auds)) => auds.iter().any(matches),
        None => false,
    }
}

enum Challenge {
    /// No token, a 401 that says where to log in.
    Login,
    /// A token that's bad, expired or for someone else, a 401.
    InvalidToken,
    /// A good token without the scopes a tool needs, a 403 with the scopes to ask for.
    InsufficientScope(String),
}

/// The 401 / 403 with a `WWW-Authenticate` header that points MCP clients to the metadata.
fn challenge(shared: &RouterSharedState, challenge: Challenge) -> web::HttpResponse {
    let mut header = String::from("Bearer");
    let auth = shared.mcp.as_ref().and_then(|mcp| mcp.config.auth.as_ref());
    if let Some(url) = auth.and_then(|auth| resource_metadata_url(&auth.resource)) {
        header.push_str(&format!(" resource_metadata=\"{url}\""));
    }
    let mut response = match &challenge {
        Challenge::Login => web::HttpResponse::Unauthorized(),
        Challenge::InvalidToken => {
            header.push_str(", error=\"invalid_token\"");
            web::HttpResponse::Unauthorized()
        }
        Challenge::InsufficientScope(scope) => {
            header.push_str(&format!(
                ", error=\"insufficient_scope\", scope=\"{scope}\""
            ));
            web::HttpResponse::Forbidden()
        }
    };
    response
        .header(http::header::WWW_AUTHENTICATE, header)
        .take()
        .into()
}

pub const PROTECTED_RESOURCE_PATH: &str = "/.well-known/oauth-protected-resource";

/// `GET /.well-known/oauth-protected-resource[/mcp]`, RFC 9728.
pub async fn protected_resource_handler(
    state: &RouterAppState,
    _: (),
    _req: HttpRequest,
) -> web::HttpResponse {
    let Some(auth) = state
        .shared
        .mcp
        .as_ref()
        .and_then(|mcp| mcp.config.auth.as_ref())
    else {
        return web::HttpResponse::NotFound().into();
    };
    let mut document = json!({
        "resource": auth.resource,
        "authorization_servers": auth.authorization_servers,
        "bearer_methods_supported": ["header"],
    });
    if !auth.scopes_supported.is_empty() {
        document["scopes_supported"] = json!(auth.scopes_supported);
    }
    json_response(document)
}

/// Where the protected resource metadata is served: the bare well-known path, the one for the
/// endpoint's path, and the one for `auth.resource`, which the 401 challenge points to. A proxy
/// can put the endpoint under another path than the router's.
pub fn metadata_paths(mcp_path: &str, auth: Option<&McpAuthConfig>) -> Vec<String> {
    let mut paths = vec![
        PROTECTED_RESOURCE_PATH.to_string(),
        format!("{PROTECTED_RESOURCE_PATH}{mcp_path}"),
    ];
    let resource_path = auth
        .and_then(|auth| url::Url::parse(&auth.resource).ok())
        .map(|url| url.path().trim_end_matches('/').to_string())
        .filter(|path| !path.is_empty());
    if let Some(path) = resource_path {
        let path = format!("{PROTECTED_RESOURCE_PATH}{path}");
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// RFC 9728: the well-known part goes between the host and the resource's path, so
/// `https://api.example.com/mcp` has its metadata at
/// `https://api.example.com/.well-known/oauth-protected-resource/mcp`.
fn resource_metadata_url(resource: &str) -> Option<String> {
    let url = url::Url::parse(resource).ok()?;
    let path = url.path().trim_end_matches('/');
    Some(format!(
        "{}{}{}",
        url.origin().ascii_serialization(),
        PROTECTED_RESOURCE_PATH,
        path
    ))
}

struct CallContext<'a> {
    req: &'a HttpRequest,
    app: &'a RouterAppState,
    mcp: &'a McpRuntime,
    jwt: &'a Jwt,
    /// Set when a tool hit fields the token's scopes don't cover, and asking for more could
    /// help: the scopes for a 403 `insufficient_scope` challenge.
    scope_challenge: std::cell::RefCell<Option<String>>,
}

type RpcResult = Result<Value, (i64, String)>;

impl CallContext<'_> {
    async fn supergraph(&self) -> Result<SelectedSupergraph, (i64, String)> {
        match self.app.schema.select_supergraph(self.req).await {
            Ok(Some(supergraph)) => Ok(supergraph),
            Ok(None) => Err((
                -32603,
                "no supergraph loaded yet, try again soon".to_string(),
            )),
            Err(err) => Err((-32603, err.to_string())),
        }
    }

    async fn list_tools(&self) -> RpcResult {
        let supergraph = self.supergraph().await?;
        let tool_set = self.mcp.tools(&supergraph, &self.app.shared).await;
        let mut tools: Vec<Value> = tool_set.tools().iter().map(|t| t.to_json()).collect();
        if self.explore_allowed(&supergraph) {
            tools.extend(explore::tool_definitions(&self.mcp.config.explore));
        }
        Ok(json!({ "tools": tools }))
    }

    async fn call_tool(&self, params: &Value) -> RpcResult {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err((-32602, "tools/call needs a tool name".to_string()));
        };
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(arguments)) => arguments.clone(),
            Some(_) => return Err((-32602, "tool arguments must be an object".to_string())),
        };

        let supergraph = self.supergraph().await?;
        let tool_set = self.mcp.tools(&supergraph, &self.app.shared).await;
        if let Some(tool) = tool_set.get(name) {
            return Ok(self.call_operation_tool(tool, arguments, &supergraph).await);
        }
        if self.explore_allowed(&supergraph) {
            if let Some(result) = explore::call(self, &supergraph, name, &arguments).await {
                return Ok(result);
            }
        }
        Err((-32602, format!("unknown tool: {name}")))
    }

    /// Explore tools show the schema, so they follow the introspection policy too.
    fn explore_allowed(&self, _supergraph: &SelectedSupergraph) -> bool {
        let explore = &self.mcp.config.explore;
        if !explore.enabled && explore.execute == crate::config::mcp::McpExecuteMode::Off {
            return false;
        }
        let allowed =
            self.app.shared.introspection_policy.resolve(|| {
                VrlValue::Object(BTreeMap::from([("request".into(), self.request_vrl())]))
            });
        match allowed {
            Ok(allowed) => allowed,
            Err(err) => {
                error!(target: LOG_TARGET, error = %err, "introspection policy failed, explore tools are hidden");
                false
            }
        }
    }

    async fn call_operation_tool(
        &self,
        tool: &Tool,
        mut arguments: Map<String, Value>,
        supergraph: &SelectedSupergraph,
    ) -> Value {
        for (variable, program) in &tool.injects {
            // the agent never gets to set these
            arguments.remove(variable);
            match self.run_inject(program) {
                Ok(value) => {
                    arguments.insert(variable.clone(), value);
                }
                Err(err) => {
                    warn!(target: LOG_TARGET, tool = tool.name, variable, error = %err, "inject expression failed");
                    return tool_error(format!("couldn't fill in ${variable}: {err}"));
                }
            }
        }

        let response = match self
            .run_graphql(
                tool.document.clone(),
                Some(tool.operation_name.clone()),
                arguments,
                supergraph,
                &tool.name,
            )
            .await
        {
            Ok(response) => response,
            Err(err) => return tool_error(err),
        };

        if has_errors(&response) {
            if let Some(scope) = self.scopes_to_ask_for(tool, &response, supergraph) {
                *self.scope_challenge.borrow_mut() = Some(scope);
            }
            return tool_error(explore::with_schema_hints(
                &response.to_string(),
                &supergraph.snapshot.planner.consumer_schema.document,
            ));
        }

        let mut data = response.get("data").cloned().unwrap_or(Value::Null);
        for key in &tool.output_path {
            data = data.get(key).cloned().unwrap_or(Value::Null);
        }
        let mut result = json!({
            "content": [{ "type": "text", "text": data.to_string() }],
            "isError": false,
        });
        if tool.output_schema.is_some() && data.is_object() {
            result["structuredContent"] = data;
        }
        result
    }

    /// The scopes for an `insufficient_scope` challenge: when every authorization error is a
    /// `@requiresScopes` the token doesn't meet, its scopes plus the missing ones, so logging in
    /// again doesn't lose any. `None` for anything scopes can't fix (`@policy`).
    fn scopes_to_ask_for(
        &self,
        tool: &Tool,
        response: &Value,
        supergraph: &SelectedSupergraph,
    ) -> Option<String> {
        self.mcp.config.auth.as_ref()?;
        let Jwt::Authenticated(context) = self.jwt else {
            return None;
        };
        let errors = response["errors"].as_array()?;
        let mut paths = Vec::new();
        for error in errors {
            if error["extensions"]["code"].as_str() != Some("UNAUTHORIZED_FIELD_OR_TYPE") {
                continue;
            }
            paths.push(error["extensions"]["affectedPath"].as_str()?);
        }
        if paths.is_empty() {
            return None;
        }
        let held = context.extract_scopes().unwrap_or_default();
        let schema = &supergraph.snapshot.planner.consumer_schema.document;
        let missing = scopes::missing_scopes(
            &json_schema::type_map(schema),
            &tool.root_type,
            &tool.document,
            &supergraph.runtime.authorization,
            &held,
            &paths,
        )?;
        Some(
            held.into_iter()
                .chain(missing)
                .collect::<Vec<_>>()
                .join(" "),
        )
    }

    fn run_inject(&self, program: &VrlProgram) -> Result<Value, String> {
        let context = VrlValue::Object(BTreeMap::from([("request".into(), self.request_vrl())]));
        let value = program.execute(context).map_err(|err| err.to_string())?;
        Ok(vrl_to_json(value))
    }

    /// `.request` for VRL: method, headers, url and jwt, the same shape the rest of the router uses.
    fn request_vrl(&self) -> VrlValue {
        let jwt = match self.jwt {
            Jwt::Authenticated(context) => {
                let claims = context
                    .get_claims_value()
                    .map(|claims| claims.to_vrl_value())
                    .unwrap_or(VrlValue::Object(BTreeMap::new()));
                let scopes = context
                    .extract_scopes()
                    .unwrap_or_default()
                    .into_iter()
                    .map(VrlValue::from)
                    .collect();
                VrlValue::Object(BTreeMap::from([
                    ("authenticated".into(), VrlValue::Boolean(true)),
                    ("token".into(), context.token_raw.as_str().into()),
                    (
                        "prefix".into(),
                        context.token_prefix.as_deref().unwrap_or_default().into(),
                    ),
                    ("claims".into(), claims),
                    ("scopes".into(), VrlValue::Array(scopes)),
                ]))
            }
            Jwt::Unauthenticated => VrlValue::Object(BTreeMap::from([
                ("authenticated".into(), VrlValue::Boolean(false)),
                ("token".into(), VrlValue::Null),
                ("prefix".into(), VrlValue::Null),
                ("claims".into(), VrlValue::Object(BTreeMap::new())),
                ("scopes".into(), VrlValue::Array(vec![])),
            ])),
        };
        VrlValue::Object(BTreeMap::from([
            ("method".into(), self.req.method().as_str().into()),
            (
                "headers".into(),
                ntex_header_map_to_vrl_value(self.req.headers()),
            ),
            (
                "url".into(),
                crate::vrl::expressions::url_to_vrl_value(self.req.uri()),
            ),
            ("jwt".into(), jwt),
        ]))
    }

    /// Runs one GraphQL operation through the regular pipeline and returns its JSON response.
    async fn run_graphql(
        &self,
        query: String,
        operation_name: Option<String>,
        variables: Map<String, Value>,
        supergraph: &SelectedSupergraph,
        tool_name: &str,
    ) -> Result<Value, String> {
        let shared = &self.app.shared;
        let req = self.req;

        let variables = variables
            .into_iter()
            .map(|(k, v)| {
                let v = sonic_rs::to_value(&v).unwrap_or_default();
                (k, v)
            })
            .collect();
        let graphql_params = GraphQLParams {
            query: Some(query),
            operation_name,
            variables,
            extensions: None,
        };

        let request_context = req.read_request_context().map_err(|err| err.to_string())?;
        let plugin_req_state = match (
            shared.plugins.as_ref(),
            req.extensions().get::<Arc<PluginContext>>().cloned(),
        ) {
            (Some(plugins), Some(context)) => Some(PluginRequestState {
                plugins: plugins.clone(),
                router_http_request: req.into(),
                context,
                request_context: request_context.clone(),
            }),
            _ => None,
        };

        // usage reporting shows MCP traffic as the `mcp` client, one version per tool
        let client_name = "mcp";
        let response_mode = ResponseMode::SingleOnly(SingleContentType::default());
        let usage_request_details = supergraph
            .runtime
            .hive_usage_agent
            .is_some()
            .then(|| usage_reporting::request_details_from_ntex_request(req));
        let mut metric_identity = None;

        let outcome = execute_operation(
            OperationRequest {
                method: req.method(),
                uri: req.uri(),
                path_params: Default::default(),
                headers: req.headers().clone(),
                graphql_params,
                resolved_document_id: None,
                client_name: Some(client_name),
                client_version: Some(tool_name),
                supergraph,
                plugin_req_state,
                request_context: &request_context,
                response_mode: &response_mode,
                response_header_sink: ResponseHeaderSink::default(),
                operation_span: GraphQLOperationSpan::new(),
                started_at: Instant::now(),
                usage_request_details,
                transport: Transport::Http {
                    metric_identity: &mut metric_identity,
                },
            },
            shared,
            &self.app.schema,
        );
        let timeout =
            ntex::time::sleep(shared.router_config.traffic_shaping.router.request_timeout);
        let outcome = match ntex::util::select(timeout, outcome).await {
            ntex::util::Either::Left(_) => return Err("the request timed out".to_string()),
            ntex::util::Either::Right(outcome) => outcome,
        };

        match outcome {
            Ok(OperationOutcome::Executed {
                response: SharedRouterResponse::Single(response),
                ..
            }) => serde_json::from_slice(&response.body)
                .map_err(|err| format!("couldn't read the GraphQL response: {err}")),
            Ok(OperationOutcome::Executed { .. }) => Err(
                "streamed responses (@defer, subscriptions) aren't supported over MCP".to_string(),
            ),
            Ok(OperationOutcome::EarlyResponse(response)) => Err(response_text(response)),
            Err(err) => {
                // the same error response a GraphQL client would get (plugins, masking and all)
                let response = handle_pipeline_error(err, req, shared, &response_mode);
                let text = response_text(response);
                match serde_json::from_str::<Value>(&text) {
                    // a JSON body with `errors` is a regular GraphQL response, let the caller see it
                    Ok(json) if json.get("errors").is_some() => Ok(json),
                    _ => Err(text),
                }
            }
        }
    }
}

/// The body of a response the pipeline made itself (an error, a plugin's early answer).
fn response_text(mut response: web::HttpResponse) -> String {
    let status = response.status();
    let body = match response.take_body() {
        ResponseBody::Body(Body::Bytes(bytes)) | ResponseBody::Other(Body::Bytes(bytes)) => {
            String::from_utf8_lossy(&bytes).into_owned()
        }
        _ => String::new(),
    };
    if body.is_empty() {
        return format!("the request ended with status {status}");
    }
    body
}

fn has_errors(response: &Value) -> bool {
    response
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| !errors.is_empty())
}

fn tool_error(message: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true,
    })
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn json_response(body: Value) -> web::HttpResponse {
    web::HttpResponse::Ok()
        .header(CONTENT_TYPE, "application/json")
        .body(body.to_string())
}

fn vrl_to_json(value: VrlValue) -> Value {
    match value {
        VrlValue::Bytes(bytes) => String::from_utf8_lossy(&bytes).into_owned().into(),
        VrlValue::Integer(i) => i.into(),
        VrlValue::Float(f) => json!(f.into_inner()),
        VrlValue::Boolean(b) => b.into(),
        VrlValue::Null => Value::Null,
        VrlValue::Array(items) => items.into_iter().map(vrl_to_json).collect(),
        VrlValue::Object(fields) => fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), vrl_to_json(v)))
            .collect::<Map<_, _>>()
            .into(),
        other => other.to_string().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_without_jwt_is_refused() {
        let config: &'static McpConfig = Box::leak(Box::new(McpConfig {
            enabled: true,
            auth: Some(crate::config::mcp::McpAuthConfig {
                resource: "https://api.example.com/mcp".into(),
                authorization_servers: vec!["https://auth.example.com".into()],
                scopes_supported: vec![],
            }),
            ..McpConfig::default()
        }));
        assert!(McpRuntime::new(config, false).is_err());
        assert!(McpRuntime::new(config, true).unwrap().is_some());
    }

    #[test]
    fn negotiates_protocol_version() {
        let config = Box::leak(Box::new(McpConfig::default()));
        let r = initialize(config, &json!({ "protocolVersion": "2025-06-18" }));
        assert_eq!(r["protocolVersion"], "2025-06-18");
        let r = initialize(config, &json!({ "protocolVersion": "1999-01-01" }));
        assert_eq!(r["protocolVersion"], PROTOCOL_VERSIONS[0]);
    }

    #[test]
    fn metadata_url_puts_well_known_before_the_path() {
        assert_eq!(
            resource_metadata_url("https://api.example.com/mcp").as_deref(),
            Some("https://api.example.com/.well-known/oauth-protected-resource/mcp")
        );
        assert_eq!(
            resource_metadata_url("https://api.example.com").as_deref(),
            Some("https://api.example.com/.well-known/oauth-protected-resource")
        );
    }

    #[test]
    fn vrl_values_become_json() {
        let v = VrlValue::Object(BTreeMap::from([
            ("a".into(), VrlValue::Integer(1)),
            ("b".into(), "x".into()),
            (
                "c".into(),
                VrlValue::Array(vec![VrlValue::Boolean(true), VrlValue::Null]),
            ),
        ]));
        assert_eq!(
            vrl_to_json(v),
            json!({ "a": 1, "b": "x", "c": [true, null] })
        );
    }
}
