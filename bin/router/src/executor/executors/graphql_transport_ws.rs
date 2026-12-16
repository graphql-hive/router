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

pub enum CloseCode {
    SubprotocolNotAcceptable,
    ConnectionInitTimeout,
    ConnectionAcknowledgementTimeout,
    TooManyInitialisationRequests,
    Unauthorized,
    Forbidden(String),
    BadRequest(&'static str),
    BadResponse(&'static str),
    SubscriberAlreadyExists(String),
    InternalServerError(Option<String>),
}

impl From<CloseCode> for ws::Message {
    fn from(msg: CloseCode) -> Self {
        match msg {
            CloseCode::SubprotocolNotAcceptable => ws::Message::Close(Some(ws::CloseReason {
                code: ws::CloseCode::from(4406),
                description: Some("Subprotocol not acceptable".into()),
            })),
            CloseCode::ConnectionInitTimeout => ws::Message::Close(Some(ws::CloseReason {
                code: ws::CloseCode::from(4408),
                description: Some("Connection initialisation timeout".into()),
            })),
            CloseCode::ConnectionAcknowledgementTimeout => {
                ws::Message::Close(Some(ws::CloseReason {
                    code: ws::CloseCode::from(4504),
                    description: Some("Connection acknowledgement timeout".into()),
                }))
            }
            CloseCode::TooManyInitialisationRequests => ws::Message::Close(Some(ws::CloseReason {
                code: ws::CloseCode::from(4429),
                description: Some("Too many initialisation requests".into()),
            })),
            CloseCode::Unauthorized => ws::Message::Close(Some(ws::CloseReason {
                code: ntex::ws::CloseCode::from(4401),
                description: Some("Unauthorized".into()),
            })),
            CloseCode::Forbidden(reason) => ws::Message::Close(Some(ws::CloseReason {
                code: ntex::ws::CloseCode::from(4403),
                description: Some(reason),
            })),
            CloseCode::BadRequest(reason) => ws::Message::Close(Some(ws::CloseReason {
                code: ntex::ws::CloseCode::from(4400),
                description: Some(reason.into()),
            })),
            CloseCode::BadResponse(reason) => ws::Message::Close(Some(ws::CloseReason {
                code: ntex::ws::CloseCode::from(4004),
                description: Some(reason.into()),
            })),
            CloseCode::SubscriberAlreadyExists(id) => ws::Message::Close(Some(ws::CloseReason {
                code: ws::CloseCode::from(4409),
                description: Some(format!("Subscriber for {id} already exists")),
            })),
            CloseCode::InternalServerError(reason) => ws::Message::Close(Some(ws::CloseReason {
                code: ntex::ws::CloseCode::from(4500),
                description: reason.or(Some("Internal Server Error".into())),
            })),
        }
    }
}

/// A close that tells the client to reconnect, for failures a new connection can fix.
///
/// `graphql-ws` and most other GraphQL over WebSocket clients reconnect after these codes, and
/// resubscribe their operations once the new connection is acknowledged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryableClose {
    /// `4403`, the credentials were refused. The client can reconnect with new ones.
    Forbidden,
    /// `1001`, the subgraph is going away, like on a restart.
    GoingAway,
    /// `4503`, the subgraph, or the router, can't serve the operation right now.
    ServiceUnavailable,
}

impl RetryableClose {
    pub fn code(self) -> u16 {
        match self {
            Self::Forbidden => 4403,
            Self::GoingAway => 1001,
            Self::ServiceUnavailable => 4503,
        }
    }

    /// The close for a client whose operation lost its subgraph WebSocket connection, given the
    /// code the subgraph closed it with. Codes about the router's own connection to the subgraph
    /// mean nothing to the client, so they all become [`Self::ServiceUnavailable`].
    pub fn from_subgraph_close(code: Option<u16>) -> Self {
        match code {
            Some(4401 | 4403) => Self::Forbidden,
            Some(1001) => Self::GoingAway,
            _ => Self::ServiceUnavailable,
        }
    }

    /// The close for a client whose operation got this HTTP status, from a subgraph or from a
    /// plugin or coprocessor that ended it. `None` for statuses reconnecting doesn't fix.
    pub fn from_status(status: http::StatusCode) -> Option<Self> {
        match status.as_u16() {
            401 | 403 => Some(Self::Forbidden),
            429 | 500..=599 => Some(Self::ServiceUnavailable),
            _ => None,
        }
    }
}

impl From<RetryableClose> for ws::Message {
    fn from(close: RetryableClose) -> Self {
        let description = match close {
            RetryableClose::Forbidden => "Forbidden",
            RetryableClose::GoingAway => "Going away",
            RetryableClose::ServiceUnavailable => "Service unavailable",
        };
        ws::Message::Close(Some(ws::CloseReason {
            code: ws::CloseCode::from(close.code()),
            description: Some(description.into()),
        }))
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

    #[test]
    fn retryable_close_codes() {
        assert_eq!(RetryableClose::Forbidden.code(), 4403);
        assert_eq!(RetryableClose::GoingAway.code(), 1001);
        assert_eq!(RetryableClose::ServiceUnavailable.code(), 4503);
    }

    #[test]
    fn retryable_close_is_a_close_frame_with_its_code() {
        let ws::Message::Close(Some(reason)) = RetryableClose::ServiceUnavailable.into() else {
            panic!("expected a close frame with a reason");
        };
        assert_eq!(u16::from(reason.code), 4503);
    }

    #[test]
    fn retryable_close_from_subgraph_close() {
        for code in [4401, 4403] {
            assert_eq!(
                RetryableClose::from_subgraph_close(Some(code)),
                RetryableClose::Forbidden,
                "{code}"
            );
        }
        assert_eq!(
            RetryableClose::from_subgraph_close(Some(1001)),
            RetryableClose::GoingAway
        );
        // codes about the router's own connection mean nothing to the client
        for code in [
            None,
            Some(1000),
            Some(1002),
            Some(1011),
            Some(4400),
            Some(4408),
            Some(4500),
        ] {
            assert_eq!(
                RetryableClose::from_subgraph_close(code),
                RetryableClose::ServiceUnavailable,
                "{code:?}"
            );
        }
    }

    #[test]
    fn retryable_close_from_status() {
        for status in [401, 403] {
            assert_eq!(
                RetryableClose::from_status(http::StatusCode::from_u16(status).unwrap()),
                Some(RetryableClose::Forbidden),
                "{status}"
            );
        }
        for status in [429, 500, 502, 503, 504] {
            assert_eq!(
                RetryableClose::from_status(http::StatusCode::from_u16(status).unwrap()),
                Some(RetryableClose::ServiceUnavailable),
                "{status}"
            );
        }
        // the same request fails the same way after reconnecting
        for status in [200, 400, 404, 413] {
            assert_eq!(
                RetryableClose::from_status(http::StatusCode::from_u16(status).unwrap()),
                None,
                "{status}"
            );
        }
    }
}
