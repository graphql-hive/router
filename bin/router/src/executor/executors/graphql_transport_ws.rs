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
    executors::{common::SubgraphExecutionRequest, error::SubgraphExecutorError},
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
}

impl CloseCode {
    /// The close code sent on the wire.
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
        }
    }
}

impl From<CloseCode> for ws::Message {
    fn from(close: CloseCode) -> Self {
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

/// The HTTP status a `graphql-transport-ws` close code from `4400` to `4599` stands for: the
/// protocol's close codes are `4000` plus an HTTP status, so `4403` is `403`. `None` for any
/// other code.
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
    /// A code from `4400` to `4599` stands for an HTTP status and is read like one, except
    /// `4401`: in `graphql-transport-ws` it means the router subscribed before the subgraph's
    /// `connection_ack`, a fault on the router's side and not the client's credentials. Any other
    /// code, `1001` included, is about the router's own connection to the subgraph, which a new
    /// client connection gets afresh.
    pub fn from_subgraph_close(code: Option<u16>) -> Option<Self> {
        let Some(status) = code
            .filter(|code| *code != 4401)
            .and_then(status_from_close_code)
        else {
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
            variables.insert(
                key.to_string(),
                sonic_rs::from_slice(&value).map_err(|error| {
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

#[derive(
    Serialize,
    Debug,
    AsRefStr, // for logging the enum variant type as a string without the fields
)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    ConnectionAck {
        // NOTE: as per spec there is a "payload" field here, but we don't use it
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
            "connection_ack" => Ok(ServerMessage::ConnectionAck {}),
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
    pub fn ack() -> ws::Message {
        ServerMessage::ConnectionAck {}.into()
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
        request.raw_variable_values = Some(vec![("id", b"{".to_vec())]);

        assert!(matches!(
            SubscribePayload::try_from(request),
            Err(SubgraphExecutorError::VariablesSerializationFailure(name, _)) if name == "id"
        ));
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

    #[test]
    fn service_unavailable_is_4503() {
        assert_eq!(
            close_frame(CloseCode::ServiceUnavailable(None)),
            (4503, "Service unavailable".to_string())
        );
        assert_eq!(
            close_frame(CloseCode::ServiceUnavailable(Some("Busy".into()))),
            (4503, "Busy".to_string())
        );
    }

    fn status(code: u16) -> http::StatusCode {
        http::StatusCode::from_u16(code).expect("a valid status")
    }

    #[test]
    fn retryable_close_from_status() {
        for code in [401, 403] {
            assert_eq!(
                RetryableClose::from_status(status(code)),
                Some(RetryableClose::Forbidden),
                "{code}"
            );
        }
        for code in [408, 429, 500, 502, 503, 504, 599] {
            assert_eq!(
                RetryableClose::from_status(status(code)),
                Some(RetryableClose::ServiceUnavailable),
                "{code}"
            );
        }
        // the same request fails the same way after reconnecting
        for code in [200, 400, 404, 406, 409, 413, 422] {
            assert_eq!(RetryableClose::from_status(status(code)), None, "{code}");
        }
    }

    #[test]
    fn from_subgraph_close_reads_protocol_status() {
        assert_eq!(
            RetryableClose::from_subgraph_close(Some(4403)),
            Some(RetryableClose::Forbidden)
        );
        // the router subscribed before the ack, not the client's credentials
        assert_eq!(
            RetryableClose::from_subgraph_close(Some(4401)),
            Some(RetryableClose::ServiceUnavailable)
        );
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
    fn retryable_close_frames_name_their_cause() {
        assert_eq!(
            close_frame(RetryableClose::ServiceUnavailable.close_code(None)),
            (4503, "Service unavailable".to_string())
        );
        assert_eq!(
            close_frame(
                RetryableClose::ServiceUnavailable.close_code(Some("SUBGRAPH_REQUEST_FAILURE"))
            ),
            (
                4503,
                "Service unavailable: SUBGRAPH_REQUEST_FAILURE".to_string()
            )
        );
        assert_eq!(
            close_frame(RetryableClose::Forbidden.close_code(Some("403"))),
            (4403, "Forbidden: 403".to_string())
        );
        assert_eq!(
            close_frame(RetryableClose::Forbidden.close_code(None)),
            (4403, "Forbidden".to_string())
        );
        // the shared builder keeps a long cause within a close frame
        let (_, reason) =
            close_frame(RetryableClose::ServiceUnavailable.close_code(Some(&"X".repeat(200))));
        assert_eq!(reason.len(), MAX_CLOSE_REASON_BYTES);
    }

    #[test]
    fn status_from_close_code_reads_4400_to_4599() {
        assert_eq!(status_from_close_code(4403), Some(status(403)));
        assert_eq!(status_from_close_code(4503), Some(status(503)));
        for code in [1001, 4000, 4399, 4600] {
            assert_eq!(status_from_close_code(code), None, "{code}");
        }
    }
}
