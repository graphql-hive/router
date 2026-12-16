use crate::telemetry::logging::targets;
/// Common types and messages for the GraphQL over WebSocket Transport Protocol
/// as per the spec: https://github.com/enisdenjo/graphql-ws/blob/master/PROTOCOL.md
use ntex::ws;
use serde::{Deserialize, Serialize};
use sonic_rs::{JsonContainerTrait, JsonValueTrait, Value};
use std::collections::HashMap;
use strum::AsRefStr;
use tracing::error;

use crate::executor::{
    executors::{
        common::{FetchVariable, SubgraphExecutionRequest},
        error::SubgraphExecutorError,
    },
    response::graphql_error::GraphQLError,
};

pub const WS_SUBPROTOCOL: &str = "graphql-transport-ws";

/// The most a close frame's reason can hold: a control frame's payload is at most 125 bytes,
/// two of which are the close code (RFC 6455, section 5.5).
pub const MAX_CLOSE_REASON_BYTES: usize = 123;

/// A GraphQL over WebSocket protocol close frame. Its reason is limited to
/// [`MAX_CLOSE_REASON_BYTES`] bytes. Heartbeat and transport close frames use
/// [`ws::CloseCode`] directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseCode {
    /// The router is shutting down (`1001`). Clients can reconnect to another instance.
    GoingAway,
    SubprotocolNotAcceptable,
    ConnectionInitTimeout,
    ConnectionAcknowledgementTimeout,
    TooManyInitialisationRequests,
    Unauthorized,
    Forbidden(String),
    /// `4503`, with the default reason when `None`.
    ServiceUnavailable(Option<String>),
    BadRequest(&'static str),
    BadResponse(&'static str),
    SubscriberAlreadyExists(String),
    InternalServerError(Option<String>),
    /// Any other close a server can send, like one a plugin chose. See [`CloseFrame::new`].
    Custom(CloseFrame),
}

impl CloseCode {
    /// The requested close code, before any fallback for a client-only code.
    pub fn code(&self) -> u16 {
        match self {
            Self::GoingAway => 1001,
            Self::SubprotocolNotAcceptable => 4406,
            Self::ConnectionInitTimeout => 4408,
            Self::ConnectionAcknowledgementTimeout => 4504,
            Self::TooManyInitialisationRequests => 4429,
            Self::Unauthorized => 4401,
            Self::Forbidden(_) => 4403,
            Self::ServiceUnavailable(_) => 4503,
            Self::BadRequest(_) => 4400,
            Self::BadResponse(_) => 4004,
            Self::SubscriberAlreadyExists(_) => 4409,
            Self::InternalServerError(_) => 4500,
            Self::Custom(frame) => frame.code,
        }
    }

    /// The close reason sent on the wire, before it is cut to [`MAX_CLOSE_REASON_BYTES`].
    fn into_reason(self) -> String {
        match self {
            Self::GoingAway => "Going away".into(),
            Self::SubprotocolNotAcceptable => "Subprotocol not acceptable".into(),
            Self::ConnectionInitTimeout => "Connection initialisation timeout".into(),
            Self::ConnectionAcknowledgementTimeout => "Connection acknowledgement timeout".into(),
            Self::TooManyInitialisationRequests => "Too many initialisation requests".into(),
            Self::Unauthorized => "Unauthorized".into(),
            Self::Forbidden(reason) => reason,
            Self::ServiceUnavailable(reason) => {
                reason.unwrap_or_else(|| "Service unavailable".into())
            }
            Self::BadRequest(reason) => reason.into(),
            Self::BadResponse(reason) => reason.into(),
            Self::SubscriberAlreadyExists(id) => format!("Subscriber for {id} already exists"),
            Self::InternalServerError(reason) => {
                reason.unwrap_or_else(|| "Internal Server Error".into())
            }
            Self::Custom(frame) => frame.reason,
        }
    }
}

impl From<CloseCode> for ws::Message {
    fn from(close: CloseCode) -> Self {
        let close = match close {
            CloseCode::Custom(frame) if !is_sendable_close_code(frame.code) => {
                CloseCode::InternalServerError(None)
            }
            close => close,
        };
        let code = close.code();
        let mut reason = close.into_reason();
        // a longer reason makes the close frame invalid, so cut it on a character boundary
        reason.truncate(reason.floor_char_boundary(MAX_CLOSE_REASON_BYTES));
        ws::Message::Close(Some(ws::CloseReason {
            code: ws::CloseCode::from(code),
            description: Some(reason),
        }))
    }
}

/// Returns the HTTP status encoded by a subgraph close code in `4400` to `4599`, or `None`
/// for other codes.
pub fn status_from_close_code(code: u16) -> Option<http::StatusCode> {
    if !(4400..=4599).contains(&code) {
        return None;
    }
    http::StatusCode::from_u16(code - 4000).ok()
}

/// The close that ends a client connection instead of an operation's failure, when
/// `websocket.close_on_retryable_error` is on and a new connection can fix the failure.
///
/// `graphql-ws` and most other GraphQL over WebSocket clients reconnect after both codes and
/// resubscribe their operations once the new connection is acknowledged. The frame itself is
/// built by [`CloseCode`], see [`RetryableClose::close_code`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryableClose {
    /// `4403`: the credentials were refused, the client can reconnect with new ones.
    Forbidden,
    /// `4503`: a subgraph, or the router, can't serve the operation right now.
    ServiceUnavailable,
}

impl RetryableClose {
    /// The close for an operation that a subgraph, plugin or coprocessor answered with this
    /// HTTP status. `None` when a new connection gets the same answer, like for a `400`.
    pub fn from_status(status: http::StatusCode) -> Option<Self> {
        match status.as_u16() {
            // not 4401: graphql-ws treats 4401 as fatal and retries 4403
            401 | 403 => Some(Self::Forbidden),
            // graphql-ws resets retries on every connection_ack, so a persistent 429
            // can keep clients reconnecting every few seconds without increasing the delay
            408 | 429 | 500..=599 => Some(Self::ServiceUnavailable),
            _ => None,
        }
    }

    /// The close for an operation whose subgraph WebSocket closed, during the handshake or
    /// mid-stream, with this close code (`None` when it closed without one).
    ///
    /// Uses the HTTP status returned by [`status_from_close_code`]. Other codes, like
    /// `1001`, concern the router's own connection to the subgraph, which a new client
    /// connection gets afresh.
    pub fn from_subgraph_close(code: Option<u16>) -> Option<Self> {
        let Some(status) = code.and_then(status_from_close_code) else {
            return Some(Self::ServiceUnavailable);
        };
        Self::from_status(status)
    }

    /// The close frame, its reason naming `cause` when given: the failure's error code, or the
    /// status a plugin or coprocessor ended the operation with. The client sees nothing else of
    /// the failure.
    pub fn close_code(self, cause: Option<&str>) -> CloseCode {
        match (self, cause) {
            (Self::Forbidden, None) => CloseCode::Forbidden("Forbidden".into()),
            (Self::Forbidden, Some(cause)) => CloseCode::Forbidden(format!("Forbidden: {cause}")),
            (Self::ServiceUnavailable, cause) => CloseCode::ServiceUnavailable(
                cause.map(|cause| format!("Service unavailable: {cause}")),
            ),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct SubscribePayload {
    #[serde(default)]
    pub query: String,
    pub operation_name: Option<String>,
    pub variables: Option<HashMap<String, Value>>,
    pub extensions: Option<HashMap<String, Value>>,
}

impl TryFrom<SubgraphExecutionRequest<'_>> for SubscribePayload {
    type Error = SubgraphExecutorError;

    fn try_from(execution_request: SubgraphExecutionRequest<'_>) -> Result<Self, Self::Error> {
        let mut variables: HashMap<String, Value> = execution_request
            .variables
            .unwrap_or_default()
            .iter()
            .map(|(key, value)| (key.to_string(), (*value).clone()))
            .collect();
        for (key, value) in execution_request.raw_variable_values.unwrap_or_default() {
            let FetchVariable::Json(bytes) = value else {
                return Err(SubgraphExecutorError::ConnectorInvalidOperation(
                    "expected a serialized GraphQL variable",
                ));
            };
            variables.insert(
                key.to_string(),
                sonic_rs::from_slice(&bytes).map_err(|error| {
                    SubgraphExecutorError::VariablesSerializationFailure(key.to_string(), error)
                })?,
            );
        }
        let variables = (!variables.is_empty()).then_some(variables);
        let query = match &execution_request.operation_name {
            Some(operation_name) => {
                let pos = execution_request.document_name_write_pos;
                let input = execution_request.query;
                let mut result = String::with_capacity(input.len() + operation_name.len() + 6);
                if pos == 0 && input.starts_with('{') {
                    result.push_str("query ");
                    result.push_str(operation_name);
                    result.push(' ');
                    result.push_str(input);
                } else {
                    result.push_str(&input[..pos]);
                    result.push(' ');
                    result.push_str(operation_name);
                    result.push_str(&input[pos..]);
                }
                result
            }
            None => execution_request.query.to_string(),
        };
        Ok(SubscribePayload {
            query,
            operation_name: execution_request.operation_name,
            variables,
            extensions: execution_request.extensions,
        })
    }
}

#[derive(
    Serialize,
    Debug,
    AsRefStr, // for logging the enum variant type as a string without the fields
)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    ConnectionInit {
        payload: Option<ConnectionInitPayload>,
    },
    Ping {},
    Pong {},
    Subscribe {
        id: String,
        payload: SubscribePayload,
    },
    Complete {
        id: String,
    },
}

// using a custom deserializer due to compatibility issues
// with internally-tagged enum deserialization #[serde(tag = "type")]
impl<'de> Deserialize<'de> for ClientMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let obj = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("expected object"))?;

        let type_key = "type".to_string();
        let msg_type = obj
            .get(&type_key)
            .and_then(|v| v.as_str())
            .ok_or_else(|| serde::de::Error::missing_field("type"))?;

        match msg_type {
            "connection_init" => {
                let payload_key = "payload".to_string();
                let payload = obj
                    .get(&payload_key)
                    .filter(|v| !v.is_null())
                    .map(|v| {
                        sonic_rs::from_str(&v.to_string())
                            .map_err(|e| serde::de::Error::custom(e.to_string()))
                    })
                    .transpose()?;
                Ok(ClientMessage::ConnectionInit { payload })
            }
            "ping" => Ok(ClientMessage::Ping {}),
            "pong" => Ok(ClientMessage::Pong {}),
            "subscribe" => {
                let id_key = "id".to_string();
                let payload_key = "payload".to_string();
                let id = obj
                    .get(&id_key)
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| serde::de::Error::missing_field("id"))?
                    .to_string();
                let payload_value = obj
                    .get(&payload_key)
                    .ok_or_else(|| serde::de::Error::missing_field("payload"))?;
                let payload: SubscribePayload = sonic_rs::from_str(&payload_value.to_string())
                    .map_err(|e| serde::de::Error::custom(e.to_string()))?;
                Ok(ClientMessage::Subscribe { id, payload })
            }
            "complete" => {
                let id_key = "id".to_string();
                let id = obj
                    .get(&id_key)
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| serde::de::Error::missing_field("id"))?
                    .to_string();
                Ok(ClientMessage::Complete { id })
            }
            other => Err(serde::de::Error::unknown_variant(
                other,
                &["connection_init", "ping", "pong", "subscribe", "complete"],
            )),
        }
    }
}

impl ClientMessage {
    pub fn init(payload: Option<ConnectionInitPayload>) -> ws::Message {
        ClientMessage::ConnectionInit { payload }.into()
    }

    pub fn ping() -> ws::Message {
        ServerMessage::Ping {}.into()
    }

    pub fn pong() -> ws::Message {
        ServerMessage::Pong {}.into()
    }

    pub fn subscribe(id: String, payload: SubscribePayload) -> ws::Message {
        ClientMessage::Subscribe { id, payload }.into()
    }

    pub fn complete(id: String) -> ws::Message {
        ClientMessage::Complete { id }.into()
    }
}

impl From<ClientMessage> for ws::Message {
    fn from(msg: ClientMessage) -> Self {
        match sonic_rs::to_string(&msg) {
            Ok(text) => ws::Message::Text(text.into()),
            Err(e) => {
                error!(target: targets::WEBSOCKET_CLIENT, error = ?e, "Failed to serialize client message to JSON");

                CloseCode::InternalServerError(None).into()
            }
        }
    }
}

/// The connection init message payload MUST be a map of string to arbitrary JSON
/// values as per the spec. We represent this as a HashMap<String, Value>.
#[derive(Serialize, Debug, Clone)]
pub struct ConnectionInitPayload {
    #[serde(flatten)]
    pub fields: HashMap<String, Value>,
}

impl<'de> Deserialize<'de> for ConnectionInitPayload {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let obj = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("expected object"))?;

        let mut fields = HashMap::new();
        for (k, v) in obj.iter() {
            fields.insert(k.to_string(), v.clone());
        }

        Ok(ConnectionInitPayload { fields })
    }
}

impl ConnectionInitPayload {
    pub fn new(fields: HashMap<String, Value>) -> Self {
        Self { fields }
    }

    /// The headers the router reads from the payload: its `headers` object when it has one, all
    /// its fields otherwise. Values that aren't strings, numbers or booleans are left out.
    ///
    /// Whether the router propagates them to the connection's operations depends on the
    /// `websocket.headers` configuration.
    pub fn headers(&self) -> ntex::http::HeaderMap {
        match self
            .fields
            .get("headers")
            .and_then(|headers| headers.as_object())
        {
            Some(headers) => headers_from_fields(headers.iter()),
            None => headers_from_fields(self.fields.iter().map(|(k, v)| (k.as_str(), v))),
        }
    }
}

impl From<http::HeaderMap> for ConnectionInitPayload {
    fn from(headers: http::HeaderMap) -> Self {
        let fields: HashMap<String, Value> = headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|v| (name.to_string(), Value::from(v)))
            })
            .collect();
        Self::new(fields)
    }
}

/// Parses headers from JSON fields. Only stringifiable values are included; nulls, arrays,
/// objects and other non-primitive values are ignored.
pub(crate) fn headers_from_fields<'a>(
    fields: impl Iterator<Item = (&'a str, &'a Value)>,
) -> ntex::http::HeaderMap {
    use ntex::http::header::{HeaderName, HeaderValue};

    let mut header_map = ntex::http::HeaderMap::new();

    for (key, value) in fields {
        let Ok(name) = HeaderName::try_from(key) else {
            continue;
        };
        let header_value = if let Some(s) = value.as_str() {
            HeaderValue::try_from(s).ok()
        } else if let Some(b) = value.as_bool() {
            Some(HeaderValue::from_static(if b { "true" } else { "false" }))
        } else if let Some(n) = value.as_i64() {
            Some(HeaderValue::from(n))
        } else if let Some(n) = value.as_u64() {
            Some(HeaderValue::from(n))
        } else if let Some(f) = value.as_f64() {
            // f64 has no HeaderValue::From impl, string alloc unavoidable
            HeaderValue::try_from(f.to_string()).ok()
        } else {
            None // ignore nulls, arrays, objects
        };
        if let Some(val) = header_value {
            header_map.insert(name, val);
        }
    }

    header_map
}

#[derive(
    Serialize,
    Debug,
    AsRefStr, // for logging the enum variant type as a string without the fields
)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    ConnectionAck {
        #[serde(skip_serializing_if = "Option::is_none")]
        payload: Option<sonic_rs::Object>,
    },
    Ping {},
    Pong {},
    Next {
        id: String,
        payload: Value,
    },
    Error {
        id: String,
        payload: Vec<GraphQLError>,
    },
    Complete {
        id: String,
    },
}

// using a custom deserializer due to compatibility issues
// with internally-tagged enum deserialization #[serde(tag = "type")]
impl<'de> Deserialize<'de> for ServerMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let obj = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("expected object"))?;

        let type_key = "type".to_string();
        let msg_type = obj
            .get(&type_key)
            .and_then(|v| v.as_str())
            .ok_or_else(|| serde::de::Error::missing_field("type"))?;

        match msg_type {
            // note: we ignore the payload of a subgraph's connection_ack
            "connection_ack" => Ok(ServerMessage::ConnectionAck { payload: None }),
            "ping" => Ok(ServerMessage::Ping {}),
            "pong" => Ok(ServerMessage::Pong {}),
            "next" => {
                let id_key = "id".to_string();
                let payload_key = "payload".to_string();
                let id = obj
                    .get(&id_key)
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| serde::de::Error::missing_field("id"))?
                    .to_string();
                let payload = obj.get(&payload_key).cloned().unwrap_or_else(Value::new);
                Ok(ServerMessage::Next { id, payload })
            }
            "error" => {
                let id_key = "id".to_string();
                let payload_key = "payload".to_string();
                let id = obj
                    .get(&id_key)
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| serde::de::Error::missing_field("id"))?
                    .to_string();
                let payload_value = obj
                    .get(&payload_key)
                    .ok_or_else(|| serde::de::Error::missing_field("payload"))?;
                let payload: Vec<GraphQLError> = sonic_rs::from_str(&payload_value.to_string())
                    .map_err(|e| serde::de::Error::custom(e.to_string()))?;
                Ok(ServerMessage::Error { id, payload })
            }
            "complete" => {
                let id_key = "id".to_string();
                let id = obj
                    .get(&id_key)
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| serde::de::Error::missing_field("id"))?
                    .to_string();
                Ok(ServerMessage::Complete { id })
            }
            other => Err(serde::de::Error::unknown_variant(
                other,
                &[
                    "connection_ack",
                    "ping",
                    "pong",
                    "next",
                    "error",
                    "complete",
                ],
            )),
        }
    }
}

impl ServerMessage {
    /// `connection_ack`, carrying `payload` when there is one.
    pub fn ack(payload: Option<sonic_rs::Object>) -> ws::Message {
        ServerMessage::ConnectionAck { payload }.into()
    }

    pub fn ping() -> ws::Message {
        ServerMessage::Ping {}.into()
    }

    pub fn pong() -> ws::Message {
        ServerMessage::Pong {}.into()
    }

    pub fn next(id: &str, body: &[u8]) -> ws::Message {
        let payload = match sonic_rs::from_slice(body) {
            Ok(value) => value,
            Err(err) => {
                error!(target: targets::WEBSOCKET_CLIENT, error = ?err, "Failed to serialize plan execution output body");

                return CloseCode::InternalServerError(None).into();
            }
        };
        ServerMessage::Next {
            id: id.to_string(),
            payload,
        }
        .into()
    }

    pub fn error(id: &str, errors: &[GraphQLError]) -> ws::Message {
        ServerMessage::Error {
            id: id.to_string(),
            payload: errors.to_vec(),
        }
        .into()
    }

    pub fn complete(id: &str) -> ws::Message {
        ServerMessage::Complete { id: id.to_string() }.into()
    }
}

impl From<ServerMessage> for ws::Message {
    fn from(msg: ServerMessage) -> Self {
        match sonic_rs::to_string(&msg) {
            Ok(text) => ws::Message::Text(text.into()),
            Err(e) => {
                error!(target: targets::WEBSOCKET_CLIENT, error = ?e, "Failed to serialize server message to JSON");
                CloseCode::InternalServerError(None).into()
            }
        }
    }
}

/// The code and reason of a close frame.
///
/// [`CloseFrame::new`] only accepts codes a server can send. A frame received from a peer
/// keeps its original code. Reusing a client-only code in [`CloseCode::Custom`] sends
/// `4500` "Internal Server Error" instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseFrame {
    code: u16,
    reason: String,
}

impl CloseFrame {
    /// A close with this code and reason, or `None` when a server can't send the code
    /// (RFC 6455, section 7.4): only `1000` to `1003`, `1007` to `1009`, `1011` to `1014` and
    /// `3000` to `4999` can be sent. A reason longer than [`MAX_CLOSE_REASON_BYTES`] is cut
    /// short on a character boundary when the frame is sent.
    pub fn new(code: u16, reason: impl Into<String>) -> Option<Self> {
        is_sendable_close_code(code).then(|| Self {
            code,
            reason: reason.into(),
        })
    }

    /// The close code.
    pub fn code(&self) -> u16 {
        self.code
    }

    /// The close reason, empty when the frame had none.
    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// A close frame as it was sent or received, whatever its code.
    pub(crate) fn from_close_reason(close: &ws::CloseReason) -> Self {
        Self {
            code: close.code.into(),
            reason: close.description.clone().unwrap_or_default(),
        }
    }
}

/// Whether a server can send this code in a close frame (RFC 6455, section 7.4). `1010` is
/// for clients only, and `1004`, `1005`, `1006` and `1015` are never sent.
fn is_sendable_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1009 | 1011..=1014 | 3000..=4999)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderMap;

    fn make_request(
        anonymous_document_str: &'static str,
        document_name_write_pos: usize,
        operation_name: Option<String>,
    ) -> SubgraphExecutionRequest<'static> {
        SubgraphExecutionRequest {
            query: anonymous_document_str,
            document_name_write_pos,
            dedupe: false,
            operation_name,
            variables: None,
            headers: HeaderMap::new(),
            raw_variable_values: None,
            extensions: None,
            custom_scalar_paths: None,
            response_shape: None,
            connection_fingerprint: None,
            query_hash: None,
            is_query: false,
        }
    }

    #[test]
    fn subscribe_payload_from_request_inlines_operation_name_in_query() {
        let request = make_request(
            "query { me { id } }",
            5,
            Some("GetMe_accounts_0".to_string()),
        );

        let payload = SubscribePayload::try_from(request).unwrap();

        assert_eq!(payload.query, "query GetMe_accounts_0 { me { id } }");
        assert_eq!(payload.operation_name.as_deref(), Some("GetMe_accounts_0"));
    }

    #[test]
    fn subscribe_payload_from_request_without_operation_name_keeps_original_query() {
        let request = make_request("query { me { id } }", 5, None);

        let payload = SubscribePayload::try_from(request).unwrap();

        assert_eq!(payload.query, "query { me { id } }");
        assert_eq!(payload.operation_name, None);
    }

    #[test]
    fn subscribe_payload_from_request_inlines_name_for_shorthand_query() {
        let request = make_request("{ me { id } }", 0, Some("GetMe_accounts_0".to_string()));

        let payload = SubscribePayload::try_from(request).unwrap();

        assert_eq!(payload.query, "query GetMe_accounts_0 { me { id } }");
    }

    #[test]
    fn subscribe_payload_rejects_invalid_raw_variable_json() {
        let mut request = make_request("query($id: ID!) { user(id: $id) { id } }", 5, None);
        request.raw_variable_values = Some(vec![("id", FetchVariable::Json(b"{".to_vec()))]);

        assert!(matches!(
            SubscribePayload::try_from(request),
            Err(SubgraphExecutorError::VariablesSerializationFailure(name, _)) if name == "id"
        ));
    }

    #[test]
    fn custom_closes_only_take_codes_a_server_can_send() {
        for code in [
            1000, 1001, 1002, 1003, 1007, 1008, 1009, 1011, 1012, 1013, 1014,
        ] {
            assert!(CloseFrame::new(code, "").is_some(), "{code}");
        }
        for code in [3000, 4000, 4403, 4504, 4999] {
            assert!(CloseFrame::new(code, "").is_some(), "{code}");
        }
        for code in [0, 999, 1004, 1005, 1006, 1010, 1015, 1016, 2000, 2999, 5000] {
            assert_eq!(CloseFrame::new(code, ""), None, "{code}");
        }
    }

    #[test]
    fn a_client_only_close_code_cannot_be_sent_back_as_a_custom_close() {
        let frame = CloseFrame::from_close_reason(&ws::CloseCode::Extension.into());
        assert_eq!(frame.code(), 1010);
        assert_eq!(
            close_frame(CloseCode::Custom(frame)),
            (4500, "Internal Server Error".to_string())
        );
    }

    #[test]
    fn custom_close_frames_carry_their_code_and_reason() {
        let frame = CloseFrame::new(4429, "Too many connections").expect("a sendable code");
        assert_eq!(frame.code(), 4429);
        assert_eq!(frame.reason(), "Too many connections");
        assert_eq!(
            close_frame(CloseCode::Custom(frame)),
            (4429, "Too many connections".to_string())
        );

        let exact = "x".repeat(MAX_CLOSE_REASON_BYTES);
        let frame = CloseFrame::new(4000, exact.clone()).expect("a sendable code");
        assert_eq!(close_frame(CloseCode::Custom(frame)).1, exact);

        let frame = CloseFrame::new(4000, "x".repeat(200)).expect("a sendable code");
        assert_eq!(
            close_frame(CloseCode::Custom(frame)).1,
            "x".repeat(MAX_CLOSE_REASON_BYTES)
        );

        // an empty reason is sent as just the code, like no reason at all
        let frame = CloseFrame::new(4000, "").expect("a sendable code");
        assert_eq!(close_frame(CloseCode::Custom(frame)), (4000, String::new()));
    }

    #[test]
    fn connection_ack_carries_a_payload_only_when_set() {
        let ws::Message::Text(ack) = ServerMessage::ack(None) else {
            panic!("expected a text frame");
        };
        assert_eq!(&ack[..], r#"{"type":"connection_ack"}"#);

        let payload = sonic_rs::json!({ "user": "1", "scopes": ["read"] });
        let ws::Message::Text(ack) = ServerMessage::ack(payload.into_object()) else {
            panic!("expected a text frame");
        };
        let ack: Value = sonic_rs::from_str(&ack).expect("valid json");
        assert_eq!(
            ack,
            sonic_rs::json!({
                "type": "connection_ack",
                "payload": { "user": "1", "scopes": ["read"] },
            })
        );
    }

    #[test]
    fn connection_init_payload_headers_come_from_its_headers_object_or_its_fields() {
        let payload = ConnectionInitPayload::new(HashMap::from([
            (
                "headers".to_string(),
                sonic_rs::json!({ "x-token": "abc", "x-n": 1 }),
            ),
            ("x-ignored".to_string(), Value::from("top-level")),
        ]));
        let headers = payload.headers();
        assert_eq!(headers.len(), 2);
        assert_eq!(headers.get("x-token").expect("from headers"), "abc");
        assert_eq!(headers.get("x-n").expect("from headers"), "1");

        let payload = ConnectionInitPayload::new(HashMap::from([
            ("x-token".to_string(), Value::from("abc")),
            ("x-flag".to_string(), Value::from(true)),
            ("x-object".to_string(), sonic_rs::json!({ "a": 1 })),
            ("x-null".to_string(), Value::new()),
        ]));
        let headers = payload.headers();
        assert_eq!(headers.len(), 2);
        assert_eq!(headers.get("x-token").expect("a field"), "abc");
        assert_eq!(headers.get("x-flag").expect("a field"), "true");
    }

    fn close_frame(close: CloseCode) -> (u16, String) {
        let ws::Message::Close(Some(reason)) = close.into() else {
            panic!("expected a close frame with a reason");
        };
        (
            reason.code.into(),
            reason.description.expect("every close has a reason"),
        )
    }

    #[test]
    fn close_frames_carry_their_code_and_reason() {
        assert_eq!(
            close_frame(CloseCode::ConnectionInitTimeout),
            (4408, "Connection initialisation timeout".to_string())
        );
        assert_eq!(
            close_frame(CloseCode::Forbidden("Forbidden".into())),
            (4403, "Forbidden".to_string())
        );
        assert_eq!(
            close_frame(CloseCode::InternalServerError(None)),
            (4500, "Internal Server Error".to_string())
        );
        assert_eq!(
            close_frame(CloseCode::SubscriberAlreadyExists("1".into())),
            (4409, "Subscriber for 1 already exists".to_string())
        );
    }

    #[test]
    fn close_reasons_fit_in_a_close_frame() {
        let (_, reason) = close_frame(CloseCode::SubscriberAlreadyExists("x".repeat(200)));
        assert_eq!(reason.len(), MAX_CLOSE_REASON_BYTES);

        let exact = "x".repeat(MAX_CLOSE_REASON_BYTES);
        let (_, reason) = close_frame(CloseCode::Forbidden(exact.clone()));
        assert_eq!(reason, exact, "a reason that fits is kept whole");

        // "é" is two bytes, so 123 bytes would split the 62nd one
        let (_, reason) = close_frame(CloseCode::Forbidden("é".repeat(100)));
        assert_eq!(reason, "é".repeat(61));
    }

    fn status(code: u16) -> http::StatusCode {
        http::StatusCode::from_u16(code).expect("a valid status")
    }

    #[test]
    fn from_subgraph_close_reads_protocol_status() {
        for code in [4401, 4403] {
            assert_eq!(
                RetryableClose::from_subgraph_close(Some(code)),
                Some(RetryableClose::Forbidden),
                "{code}"
            );
        }
        for code in [4408, 4429, 4500, 4503, 4504] {
            assert_eq!(
                RetryableClose::from_subgraph_close(Some(code)),
                Some(RetryableClose::ServiceUnavailable),
                "{code}"
            );
        }
        // a new connection gets the same answer, so it goes out as the operation's result
        for code in [4400, 4404, 4406, 4409] {
            assert_eq!(
                RetryableClose::from_subgraph_close(Some(code)),
                None,
                "{code}"
            );
        }
        // about the router's own connection to the subgraph
        for code in [
            None,
            Some(1000),
            Some(1001),
            Some(1002),
            Some(1011),
            Some(4004),
            Some(4600),
        ] {
            assert_eq!(
                RetryableClose::from_subgraph_close(code),
                Some(RetryableClose::ServiceUnavailable),
                "{code:?}"
            );
        }
    }

    #[test]
    fn status_from_close_code_reads_4400_to_4599() {
        for code in 4400..=4599 {
            assert_eq!(
                status_from_close_code(code),
                Some(status(code - 4000)),
                "{code}"
            );
        }
        for code in [1001, 4000, 4399, 4600] {
            assert_eq!(status_from_close_code(code), None, "{code}");
        }
    }
}
