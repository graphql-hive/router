use std::{cell::RefCell, collections::HashMap, rc::Rc, time::Duration, time::Instant};

use crate::config::websocket::{
    DEFAULT_CONNECTION_INIT_TIMEOUT, DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_HEARTBEAT_TIMEOUT,
};
use crate::telemetry::logging::targets;
use ntex::{
    channel::oneshot,
    util::Bytes,
    ws::{self, WsSink},
};
use tracing::{debug, error, warn};

use super::graphql_transport_ws::{CloseCode, ConnectionInitPayload};

/// Shared WebSocket state for both client and server implementations.
pub struct WsState<T> {
    /// The moment of the last heartbeat received from the peer. This is used
    /// to detect stale connections and drop them on timeout.
    pub last_heartbeat: Instant,
    /// Indicates whether the handshake message has been received or the handshake timed out.
    ///
    /// - Server received ConnectionInit
    /// - Client received ConnectionAck
    ///
    /// The server rejects duplicate or late `connection_init` messages, including those
    /// received while it waits for the peer to answer the timeout close.
    ///
    /// Do not confuse it with acknowledged_tx.
    pub handshake_received: bool,
    /// Either peer has initiated a close, so the server must not start new operations.
    pub closing: bool,
    /// Sender to indicate that the handshake has been completed and that
    /// the timeout task should cancel.
    ///
    /// When `None`, the handshake has been completed.
    pub acknowledged_tx: Option<oneshot::Sender<()>>,
    /// Payload from the connection init message.
    pub init_payload: Option<ConnectionInitPayload>,
    /// Active operations on the WebSocket connection.
    ///
    /// - The server maps operation IDs to guards so `complete` can cancel an operation even
    ///   while its setup is pending.
    /// - Client subscriptions map subscription IDs to their response senders.
    pub subscriptions: HashMap<String, T>,
}

impl<T> WsState<T> {
    pub fn new(acknowledged_tx: oneshot::Sender<()>) -> Self {
        Self {
            last_heartbeat: Instant::now(),
            handshake_received: false,
            closing: false,
            acknowledged_tx: Some(acknowledged_tx),
            init_payload: None,
            subscriptions: HashMap::new(),
        }
    }

    /// State for a client connection, which awaits the server's `connection_ack` itself, so
    /// nothing listens for the handshake completion.
    pub(crate) fn new_client() -> Self {
        let (acknowledged_tx, _) = oneshot::channel();
        Self::new(acknowledged_tx)
    }

    pub fn is_acknowledged(&self) -> bool {
        self.acknowledged_tx.is_none()
    }

    /// Checks if the connection has been acknowledged; if not, returns a close
    /// frame for the peer.
    pub fn check_acknowledged(&self) -> Option<ws::Message> {
        if self.is_acknowledged() {
            None
        } else {
            Some(CloseCode::Unauthorized.into())
        }
    }

    pub fn complete_handshake(&mut self) {
        if let Some(tx) = self.acknowledged_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// How often the router pings a subgraph connection. Client connections use
/// `websocket.heartbeat.interval`, which defaults to the same value.
pub const HEARTBEAT_INTERVAL: Duration = DEFAULT_HEARTBEAT_INTERVAL;
/// How long a subgraph connection can stay silent before the router closes it. Client
/// connections use `websocket.heartbeat.timeout`, which defaults to the same value.
pub const HEARTBEAT_TIMEOUT: Duration = DEFAULT_HEARTBEAT_TIMEOUT;
/// Handshake message received timeout. Client connections use `websocket.connection_init_timeout`
/// and subgraph connections `traffic_shaping.*.websocket.connection_ack_timeout`, which both
/// default to the same value.
pub const HANDSHAKE_TIMEOUT: Duration = DEFAULT_CONNECTION_INIT_TIMEOUT;

/// Ping peer every heartbeat interval.
pub async fn heartbeat<T>(
    state: Rc<RefCell<WsState<T>>>,
    sink: WsSink,
    mut stop_rx: oneshot::Receiver<()>,
) {
    tokio::select! {
        end = ping_until_unresponsive(&state, &sink, HEARTBEAT_INTERVAL, HEARTBEAT_TIMEOUT) => {
            match end {
                HeartbeatEnd::Unresponsive => {
                    debug!(target: targets::WEBSOCKET_CLIENT, "WebSocket heartbeat timeout, closing connection");
                    let _ = sink.send(unresponsive_peer_close()).await;
                }
                HeartbeatEnd::PingFailed => {
                    warn!(target: targets::WEBSOCKET_CLIENT, "Failed to send WebSocket heartbeat ping, stopping heartbeat task");
                }
            }
        }
        _ = &mut stop_rx => {}
    }
}

/// Why [`ping_until_unresponsive`] stopped.
pub(crate) enum HeartbeatEnd {
    /// The peer sent neither a ping nor a pong for longer than the timeout.
    Unresponsive,
    /// A ping couldn't be sent, the connection is gone.
    PingFailed,
}

/// Pings the peer every `interval` until it has been silent for longer than `timeout`, checked
/// at each ping, or a ping can't be sent. The caller closes the connection.
pub(crate) async fn ping_until_unresponsive<T>(
    state: &Rc<RefCell<WsState<T>>>,
    sink: &WsSink,
    interval: Duration,
    timeout: Duration,
) -> HeartbeatEnd {
    loop {
        tokio::time::sleep(interval).await;
        if Instant::now().duration_since(state.borrow().last_heartbeat) > timeout {
            return HeartbeatEnd::Unresponsive;
        }
        if sink
            .send(ws::Message::Ping(Bytes::default()))
            .await
            .is_err()
        {
            return HeartbeatEnd::PingFailed;
        }
    }
}

/// The close frame for a peer that stopped answering pings.
pub(crate) fn unresponsive_peer_close() -> ws::Message {
    ws::Message::Close(Some(
        // the peer is violating the WebSocket protocol by not responding
        // to the PING frames with PONG frames as required by the spec,
        // so we use the "Protocol Error" to close the connection
        ws::CloseCode::Protocol.into(),
    ))
}

/// Returns the close frame for a missing handshake. The caller sends and records the close
/// and passes in the timer so the `connection_init` hooks share its deadline.
pub async fn handshake_timeout<T>(
    state: &Rc<RefCell<WsState<T>>>,
    mut stop_rx: oneshot::Receiver<()>,
    timeout: tokio::time::Sleep,
    timeout_close_code: CloseCode,
) -> Option<ws::Message> {
    tokio::select! {
        _ = timeout => {
            // handshake_received should always be here false, but double check
            // just to avoid any potential race conditions
            if !state.borrow().handshake_received {
                warn!(target: targets::WEBSOCKET_CLIENT, "WebSocket handshake timeout, closing connection");

                // don't acknowledge a late `connection_init` while the connection is closing
                state.borrow_mut().handshake_received = true;
                return Some(timeout_close_code.into());
            }
        }
        _ = &mut stop_rx => {
            // cancelled, handshake was completed
        }
    }
    None
}

/// The frame was handled but not parsed to text. In this case the
pub enum FrameNotParsedToText {
    /// Not parsed to text but there is a message to send back to the peer.
    Message(ws::Message),
    /// Not parsed to text and nothing to send back to the peer. This happens
    /// when receiving a pong or other non-text frames that don't require a response.
    None,
    /// Connection was closed (Close frame received), nothing to send back to the peer. Holds the
    /// peer's close code, when it sent one.
    Closed(Option<u16>),
}

/// Parse WebSocket frame to text, returning messages to send back on non-parsed-text frames.
pub fn parse_frame_to_text<T>(
    frame: ws::Frame,
    state: &Rc<RefCell<WsState<T>>>,
) -> Result<String, FrameNotParsedToText> {
    match frame {
        ws::Frame::Text(text) => {
            match String::from_utf8(text.to_vec()) {
                Ok(s) => Ok(s),
                Err(e) => {
                    error!(target: targets::WEBSOCKET_CLIENT, error = ?e, "Invalid UTF-8 in WebSocket message");

                    Err(FrameNotParsedToText::Message(ws::Message::Close(Some(
                        // this one is not in the CloseCode enum because it's an internal WebSocket
                        // transport error that has nothing to do with GraphQL over WebSockets
                        ws::CloseReason {
                            code: ws::CloseCode::Unsupported,
                            description: Some("Invalid UTF-8 in message".into()),
                        },
                    ))))
                }
            }
        }
        ws::Frame::Ping(data) => {
            state.borrow_mut().last_heartbeat = Instant::now();
            Err(FrameNotParsedToText::Message(ws::Message::Pong(data)))
        }
        ws::Frame::Pong(_) => {
            state.borrow_mut().last_heartbeat = Instant::now();
            Err(FrameNotParsedToText::None)
        }
        // we don't support binary frames
        ws::Frame::Binary(_) => Err(FrameNotParsedToText::Message(ws::Message::Close(Some(
            ws::CloseReason {
                // this one is not in the CloseCode enum because it's an internal WebSocket
                // transport error that has nothing to do with GraphQL over WebSockets
                code: ws::CloseCode::Unsupported,
                description: Some("Unsupported message type".into()),
            },
        )))),
        ws::Frame::Close(reason) => {
            if let Some(close_reason) = &reason {
                debug!(target: targets::WEBSOCKET_CLIENT, code = ?close_reason.code, description = ?close_reason.description, "WebSocket connection closed");
            }

            Err(FrameNotParsedToText::Closed(
                reason.map(|reason| u16::from(reason.code)),
            ))
        }
        _ => Err(FrameNotParsedToText::None),
    }
}
