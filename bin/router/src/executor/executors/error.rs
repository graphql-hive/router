use std::sync::Arc;

use hive_console_sdk::circuit_breaker::CircuitBreakerError;
use http::{uri::InvalidUri, HeaderMap, StatusCode};
use rustls::server::VerifierBuilderError;
use strum::IntoStaticStr;

use crate::executor::{
    executors::{
        graphql_transport_ws::{status_from_close_code, RetryableClose},
        http_callback::CallbackFailure,
        multipart_subscribe, sse,
        websocket_client::WsClientError,
    },
    request_context::RequestContextError,
    response::subgraph_response::SubgraphResponse,
};

#[derive(thiserror::Error, Debug, IntoStaticStr)]
pub enum SubgraphExecutorError {
    #[error("Failed to parse endpoint \"{0}\" as URI: {1}")]
    #[strum(serialize = "SUBGRAPH_ENDPOINT_PARSE_FAILURE")]
    EndpointParseFailure(String, InvalidUri),
    #[error("Failed to build WebSocket endpoint \"{0}\" as URI: {1}")]
    #[strum(serialize = "SUBGRAPH_WEBSOCKET_ENDPOINT_BUILD_FAILURE")]
    WebSocketEndpointBuildFailure(String, http::Error),
    #[error("Failed to compile VRL expression for subgraph '{0}'. Please check your VRL expression for syntax errors. Diagnostic: {1}")]
    #[strum(serialize = "SUBGRAPH_ENDPOINT_EXPRESSION_BUILD_FAILURE")]
    EndpointExpressionBuild(String, String),
    #[error("Failed to resolve VRL expression. Runtime error: {0}")]
    #[strum(serialize = "SUBGRAPH_ENDPOINT_EXPRESSION_RESOLUTION_FAILURE")]
    EndpointExpressionResolutionFailure(String),
    #[error("VRL expression resolved to a non-string value.")]
    #[strum(serialize = "SUBGRAPH_ENDPOINT_EXPRESSION_WRONG_TYPE")]
    EndpointExpressionWrongType,
    #[error(
        "Static endpoint not found for subgraph. This is an internal error and should not happen."
    )]
    #[strum(serialize = "SUBGRAPH_STATIC_ENDPOINT_NOT_FOUND")]
    StaticEndpointNotFound,
    #[error("Failed to build request to subgraph: {0}")]
    #[strum(serialize = "SUBGRAPH_REQUEST_BUILD_FAILURE")]
    RequestBuildFailure(#[from] http::Error),
    #[error("Failed to send request to subgraph: {0}")]
    #[strum(serialize = "SUBREQUEST_HTTP_ERROR")]
    RequestFailure(#[from] hyper_util::client::legacy::Error),
    #[error("Failed to receive response: {0}")]
    #[strum(serialize = "SUBGRAPH_RESPONSE_FAILURE")]
    ResponseFailure(#[from] hyper::Error),
    #[error("Failed to serialize variable \"{0}\": {1}")]
    #[strum(serialize = "SUBGRAPH_VARIABLES_SERIALIZATION_FAILURE")]
    VariablesSerializationFailure(String, sonic_rs::Error),
    #[error("Failed to compile VRL expression for timeout for subgraph '{0}'. Please check your VRL expression for syntax errors. Diagnostic: {1}")]
    #[strum(serialize = "SUBGRAPH_TIMEOUT_EXPRESSION_BUILD_FAILURE")]
    RequestTimeoutExpressionBuild(String, String),
    #[error("Failed to resolve VRL expression for timeout for subgraph. Runtime error: {0}")]
    #[strum(serialize = "SUBGRAPH_TIMEOUT_EXPRESSION_RESOLUTION_FAILURE")]
    TimeoutExpressionResolution(String),
    #[error("Request to subgraph timed out")]
    #[strum(serialize = "SUBGRAPH_REQUEST_TIMEOUT")]
    RequestTimeout(#[from] tokio::time::error::Elapsed),
    #[error("Request to subgraph timed out waiting for a free slot")]
    #[strum(serialize = "SUBGRAPH_REQUEST_SLOT_TIMEOUT")]
    RequestSlotTimeout,
    #[error("Failed to read response body from subgraph \"{0}\": {1}")]
    #[strum(serialize = "SUBGRAPH_RESPONSE_BODY_READ_FAILURE")]
    ResponseBodyReadFailure(String, String, Arc<HeaderMap>),
    #[error("Received empty response body from subgraph \"{0}\"")]
    #[strum(serialize = "SUBGRAPH_RESPONSE_BODY_EMPTY")]
    EmptyResponseBody(String, Arc<HeaderMap>),
    #[error("Failed to deserialize subgraph response: {0}")]
    #[strum(serialize = "SUBREQUEST_MALFORMED_RESPONSE")]
    ResponseDeserializationFailure(sonic_rs::Error, Option<Arc<HeaderMap>>),
    #[error("Subgraph returned malformed response")]
    #[strum(serialize = "SUBREQUEST_MALFORMED_RESPONSE")]
    MalformedResponse(Option<Arc<HeaderMap>>),
    #[error("Invalid content type returned from subgraph '{0}': '{1}'")]
    #[strum(serialize = "SUBREQUEST_MALFORMED_RESPONSE")]
    InvalidContentType(String, String, Arc<HeaderMap>),
    #[error("Failed to decompress response from subgraph \"{0}\" (Content-Encoding: {1})")]
    #[strum(serialize = "SUBGRAPH_RESPONSE_DECOMPRESSION_FAILURE")]
    ResponseDecompressionFailure(String, String, Arc<HeaderMap>),
    #[error(transparent)]
    #[strum(serialize = "SUBGRAPH_HTTPS_CERTS_FAILURE")]
    TlsCertificatesError(#[from] TlsCertificatesError),
    #[error("Unable to create circuit breaker: {0} for subgraph \"{1}\"")]
    #[strum(serialize = "SUBGRAPH_CIRCUIT_BREAKER_CREATION_FAILURE")]
    CircuitBreakerCreationError(CircuitBreakerError, String),
    #[error("Rejected by the circuit breaker")]
    #[strum(serialize = "SUBGRAPH_CIRCUIT_BREAKER_REJECTED")]
    CircuitBreakerRejected,
    #[error("Unsupported content-type '{0}': expected 'multipart/mixed' or 'text/event-stream' for HTTP subscriptions")]
    #[strum(serialize = "SUBGRAPH_SUBSCRIPTION_UNSUPPORTED_CONTENT_TYPE")]
    UnsupportedContentTypeError(String),
    /// Holds the HTTP status, when the subgraph rejected the WebSocket upgrade.
    #[error("Failed to connect WebSocket to '{0}': {1}")]
    #[strum(serialize = "SUBGRAPH_WEBSOCKET_CONNECT_FAILURE")]
    WebSocketConnectFailure(String, String, Option<StatusCode>),
    /// Holds the subgraph's close code, when it closed the connection with one.
    #[error("WebSocket protocol handshake with '{0}' failed: {1}")]
    #[strum(serialize = "SUBGRAPH_WEBSOCKET_HANDSHAKE_FAILURE")]
    WebSocketHandshakeFailure(String, String, Option<u16>),
    #[error("WebSocket subscription stream at '{0}' closed before sending any response")]
    #[strum(serialize = "SUBGRAPH_WEBSOCKET_STREAM_CLOSED_EMPTY")]
    WebSocketStreamClosedEmpty(String),
    #[error("WebSocket executor arbiter channel closed unexpectedly")]
    #[strum(serialize = "SUBGRAPH_WEBSOCKET_ARBITER_CHANNEL_CLOSED")]
    WebSocketArbiterChannelClosed,
    #[error("WebSocket client operation failed: {0}")]
    #[strum(serialize = "SUBGRAPH_WEBSOCKET_CLIENT_FAILURE")]
    WebSocketClientFailure(#[from] WsClientError),
    #[error("Failed to parse multipart boundary from Content-Type header: {0}")]
    #[strum(serialize = "SUBGRAPH_SUBSCRIPTION_MULTIPART_BOUNDARY_PARSE_FAILURE")]
    MultipartBoundaryParseFailure(String),
    #[error("Error reading multipart subscription stream: {0}")]
    #[strum(serialize = "SUBGRAPH_SUBSCRIPTION_MULTIPART_STREAM_ERROR")]
    MultipartStreamError(Box<multipart_subscribe::ParseError>),
    #[error("Error reading SSE subscription stream: {0}")]
    #[strum(serialize = "SUBGRAPH_SUBSCRIPTION_SSE_STREAM_ERROR")]
    SseStreamError(Box<sse::ParseError>),
    #[error("Subgraph stream responded with a not-OK status code '{0}'")]
    #[strum(serialize = "SUBGRAPH_STREAM_STATUS_CODE_NOT_OK")]
    StreamStatusCodeNotOk(StatusCode),
    /// A failed completion or a lost heartbeat after the callback subscription started.
    #[error(transparent)]
    #[strum(serialize = "SUBGRAPH_HTTP_CALLBACK_FAILURE")]
    HttpCallbackFailure(#[from] CallbackFailure),
    #[error("Subgraph HTTP callback responded with a not-OK status code '{0}'")]
    #[strum(serialize = "SUBGRAPH_HTTP_CALLBACK_STATUS_CODE_NOT_OK")]
    HttpCallbackStatusCodeNotOk(StatusCode),
    #[error("HTTP Callback protocol does not support single-shot execution, use it only for subscriptions")]
    #[strum(serialize = "SUBGRAPH_HTTP_CALLBACK_NO_SINGLE")]
    HttpCallbackNoSingle,
    #[error("HTTP Callback protocol configured for subgraph but no callback configuration provided for router")]
    #[strum(serialize = "SUBGRAPH_HTTP_CALLBACK_NOT_CONFIGURED")]
    HttpCallbackNotConfigured,
    #[error("Subgraph internal server error")]
    #[strum(serialize = "SUBGRAPH_INTERNAL_SERVER_ERROR")]
    InternalServerError(Box<SubgraphResponse<'static>>),
    #[error(
        "Skipped subgraph execution because the estimated cost exceeds the maximum allowed cost"
    )]
    #[strum(serialize = "SUBGRAPH_COST_ESTIMATED_TOO_EXPENSIVE")]
    CostEstimatedTooExpensive,
    #[error("Invalid Apollo Connectors operation: {0}")]
    #[strum(serialize = "CONNECTOR_INVALID_OPERATION")]
    ConnectorInvalidOperation(&'static str),
    #[error("Apollo Connectors request context is unavailable: {0}")]
    #[strum(serialize = "CONNECTOR_REQUEST_CONTEXT_UNAVAILABLE")]
    ConnectorRequestContextUnavailable(RequestContextError),
    #[error("Apollo Connectors do not support subscriptions")]
    #[strum(serialize = "CONNECTOR_SUBSCRIPTION_UNSUPPORTED")]
    ConnectorSubscriptionUnsupported,
    #[error("Expected a single event subscription field")]
    #[strum(serialize = "EVENT_INVALID_OPERATION")]
    EventInvalidOperation,
    #[error("Event subscription request context is unavailable: {0}")]
    #[strum(serialize = "EVENT_CONTEXT_UNAVAILABLE")]
    EventContextUnavailable(RequestContextError),
    #[error("A channel template cannot contain multiple lists")]
    #[strum(serialize = "EVENT_SUBSCRIPTION_MULTIPLE_LISTS")]
    EventMultipleLists,
    #[error("No channels rendered for the event subscription")]
    #[strum(serialize = "EVENT_SUBSCRIPTION_NO_CHANNELS")]
    EventNoChannels,
    #[error("Too many channels rendered for the event subscription")]
    #[strum(serialize = "EVENT_SUBSCRIPTION_TOO_MANY_CHANNELS")]
    EventTooManyChannels,
    #[error(transparent)]
    #[strum(serialize = "EVENT_PROVIDER_ERROR")]
    EventProvider(#[from] crate::executor::executors::event_provider::EventProviderError),
}

#[derive(thiserror::Error, Debug)]
pub(crate) enum ConnectorBuildError {
    #[error(transparent)]
    Executor(#[from] SubgraphExecutorError),
    #[error("Failed to build Apollo Connectors for '{0}': {1}")]
    Build(String, String),
    #[error("Unknown event provider '{0}' for subgraph '{1}'")]
    EventProviderUnknown(String, String),
}

impl SubgraphExecutorError {
    pub fn error_code(&self) -> &'static str {
        self.into()
    }

    /// How to close a client WebSocket instead of sending this error as its operation's result,
    /// when a new connection can fix it: the subgraph's connection was refused, lost or timed
    /// out, or the subgraph answered with an authentication or availability status. `None` for
    /// an error a new connection runs into again, like a misconfigured endpoint or a malformed
    /// response.
    pub fn retryable_close(&self) -> Option<RetryableClose> {
        match self {
            Self::WebSocketHandshakeFailure(_, _, code)
            | Self::WebSocketClientFailure(WsClientError::ConnectionClosed(code)) => {
                RetryableClose::from_subgraph_close(*code)
            }
            Self::WebSocketConnectFailure(_, _, Some(status))
            | Self::StreamStatusCodeNotOk(status)
            | Self::HttpCallbackStatusCodeNotOk(status) => RetryableClose::from_status(*status),
            Self::InternalServerError(response) => {
                response.status.and_then(RetryableClose::from_status)
            }
            // the subgraph, or the connection to it, failed or went away
            Self::RequestFailure(_)
            | Self::HttpCallbackFailure(CallbackFailure::HeartbeatTimeout)
            | Self::ResponseFailure(_)
            | Self::RequestTimeout(_)
            | Self::RequestSlotTimeout
            | Self::ResponseBodyReadFailure(..)
            | Self::CircuitBreakerRejected
            | Self::WebSocketConnectFailure(_, _, None)
            | Self::WebSocketStreamClosedEmpty(_)
            | Self::WebSocketArbiterChannelClosed
            | Self::WebSocketClientFailure(
                WsClientError::MessageDispatcherClosed | WsClientError::SendFailed(_),
            ) => Some(RetryableClose::ServiceUnavailable),
            Self::MultipartStreamError(error) => match error.as_ref() {
                multipart_subscribe::ParseError::StreamReadError(_) => {
                    Some(RetryableClose::ServiceUnavailable)
                }
                multipart_subscribe::ParseError::InvalidUtf8(_)
                | multipart_subscribe::ParseError::InvalidSubgraphResponse(_)
                | multipart_subscribe::ParseError::MissingBoundary
                | multipart_subscribe::ParseError::InvalidBoundary(_)
                | multipart_subscribe::ParseError::BufferSizeLimitExceeded => None,
            },
            Self::SseStreamError(error) => match error.as_ref() {
                sse::ParseError::StreamReadError(_) => Some(RetryableClose::ServiceUnavailable),
                sse::ParseError::InvalidUtf8(_)
                | sse::ParseError::InvalidSubgraphResponse(_)
                | sse::ParseError::BufferSizeLimitExceeded => None,
            },
            // configuration, or what the subgraph sent: the same on a new connection
            Self::EndpointParseFailure(..)
            | Self::WebSocketEndpointBuildFailure(..)
            | Self::EndpointExpressionBuild(..)
            | Self::EndpointExpressionResolutionFailure(_)
            | Self::EndpointExpressionWrongType
            | Self::StaticEndpointNotFound
            | Self::RequestBuildFailure(_)
            | Self::VariablesSerializationFailure(..)
            | Self::RequestTimeoutExpressionBuild(..)
            | Self::TimeoutExpressionResolution(_)
            | Self::EmptyResponseBody(..)
            | Self::ResponseDeserializationFailure(..)
            | Self::MalformedResponse(_)
            | Self::InvalidContentType(..)
            | Self::ResponseDecompressionFailure(..)
            | Self::TlsCertificatesError(_)
            | Self::CircuitBreakerCreationError(..)
            | Self::UnsupportedContentTypeError(_)
            | Self::WebSocketClientFailure(
                WsClientError::Operation(_)
                | WsClientError::FailedToDeserializePayload
                | WsClientError::SubscriptionIdExhausted,
            )
            | Self::MultipartBoundaryParseFailure(_)
            | Self::HttpCallbackFailure(CallbackFailure::Operation(_))
            | Self::HttpCallbackNoSingle
            | Self::HttpCallbackNotConfigured
            | Self::CostEstimatedTooExpensive
            // reconnecting can't fix the connector definition or its execution context
            | Self::ConnectorInvalidOperation(_)
            | Self::ConnectorRequestContextUnavailable(_)
            | Self::ConnectorSubscriptionUnsupported
            // event providers only report a message, not whether a reconnect would help
            | Self::EventInvalidOperation
            | Self::EventContextUnavailable(_)
            | Self::EventMultipleLists
            | Self::EventNoChannels
            | Self::EventTooManyChannels
            | Self::EventProvider(_) => None,
        }
    }

    /// The HTTP status the subgraph refused or failed the request with, when it gave one. A
    /// `graphql-transport-ws` close code from `4400` to `4599` stands for the HTTP status it
    /// encodes (`4403` is `403`).
    pub fn subgraph_status(&self) -> Option<StatusCode> {
        match self {
            Self::StreamStatusCodeNotOk(status) | Self::HttpCallbackStatusCodeNotOk(status) => {
                Some(*status)
            }
            Self::WebSocketHandshakeFailure(_, _, code)
            | Self::WebSocketClientFailure(WsClientError::ConnectionClosed(code)) => {
                code.and_then(status_from_close_code)
            }
            Self::WebSocketConnectFailure(_, _, status) => *status,
            Self::InternalServerError(response) => response.status,
            _ => None,
        }
    }

    pub fn response_headers(&self) -> Option<&http::HeaderMap> {
        match self {
            Self::InternalServerError(response) => response.headers.as_deref(),
            Self::EmptyResponseBody(_, headers) => Some(headers.as_ref()),
            Self::ResponseBodyReadFailure(_, _, headers) => Some(headers.as_ref()),
            Self::ResponseDeserializationFailure(_, headers) => headers.as_deref(),
            Self::MalformedResponse(headers) => headers.as_deref(),
            Self::InvalidContentType(_, _, headers) => Some(headers.as_ref()),
            Self::ResponseDecompressionFailure(_, _, headers) => Some(headers.as_ref()),
            _ => None,
        }
    }
}

#[derive(thiserror::Error, Debug, IntoStaticStr)]
pub enum TlsCertificatesError {
    #[error("Failed to initialize or load native TLS root certificates: {0}")]
    NativeTlsCertificatesError(std::io::Error),
    #[error("Failed to load custom TLS certificate {0}: {1}")]
    CustomTlsCertificatesError(&'static str, rustls::pki_types::pem::Error),
    #[error("Unexpected invalid certificates: {0}")]
    InvalidTlsCertificates(String),
    #[error("Failed to build TLS client configuration: {0}")]
    TlsConfigFailure(#[from] rustls::Error),
    #[error("Failed to build TLS verifier: {0}")]
    TlsVerifierFailure(#[from] VerifierBuilderError),
}
