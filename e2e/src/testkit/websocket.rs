//! A `graphql-transport-ws` client whose every frame the test controls, for the cases
//! [`TestRouter::ws`](super::TestRouter::ws) can't produce: it never answers a ping or a close
//! frame on its own, so it can stay silent, misbehave, and see exactly how the router closes the
//! connection.
//!
//! Reads panic after [`RawWebSocketClient::DEFAULT_WAIT`] or the bound set by
//! [`RawWebSocketClient::with_wait`]. [`RawWebSocketClient::next_frame_within`] takes its own
//! timeout and returns `None` when it expires.

use std::{io::ErrorKind, net::SocketAddr, time::Duration};

use hive_router::executor::executors::websocket_client;
use ntex::{
    io::{Io, Sealed},
    util::Either,
    ws,
};

/// A frame the router sent to a [`RawWebSocketClient`].
#[derive(Debug, PartialEq, Eq)]
pub enum RawFrame {
    Text(String),
    Ping,
    Pong,
    /// A close frame, with its close code and reason when it has them.
    Close {
        code: Option<u16>,
        reason: Option<String>,
    },
}

impl From<ws::Frame> for RawFrame {
    fn from(frame: ws::Frame) -> Self {
        match frame {
            ws::Frame::Text(text) => {
                Self::Text(String::from_utf8(text.to_vec()).expect("text frames are utf-8"))
            }
            ws::Frame::Ping(_) => Self::Ping,
            ws::Frame::Pong(_) => Self::Pong,
            ws::Frame::Close(reason) => Self::Close {
                code: reason.as_ref().map(|reason| reason.code.into()),
                reason: reason.and_then(|reason| reason.description),
            },
            other => panic!("unexpected frame {other:?}"),
        }
    }
}

/// How a connection ended, from [`RawWebSocketClient::until_close`].
#[derive(Debug, PartialEq, Eq)]
pub struct RawClose {
    /// The text frames the router sent before it closed the connection, in order.
    pub texts: Vec<String>,
    /// The close code, or `None` when the connection ended without a close frame or the close
    /// frame had no code.
    pub code: Option<u16>,
    /// The close reason, when the close frame had one.
    pub reason: Option<String>,
}

pub struct RawWebSocketClient {
    io: Io<Sealed>,
    codec: ws::Codec,
    wait: Duration,
}

impl RawWebSocketClient {
    /// How long a read waits for the router before it fails the test.
    pub const DEFAULT_WAIT: Duration = Duration::from_secs(5);

    /// Opens a connection to the router at `addr` on `path`.
    pub async fn connect(addr: SocketAddr, path: &str) -> Self {
        let uri = format!("ws://{addr}{path}")
            .parse()
            .expect("a valid websocket url");
        let (io, codec, _) =
            tokio::time::timeout(Self::DEFAULT_WAIT, websocket_client::connect(&uri, None))
                .await
                .expect("the router did not accept the websocket connection in time")
                .expect("failed to connect to the router")
                .into_inner();
        Self {
            io,
            codec,
            wait: Self::DEFAULT_WAIT,
        }
    }

    /// Waits at most `wait` on every later read, instead of [`Self::DEFAULT_WAIT`].
    pub fn with_wait(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }

    /// Sends a frame.
    pub async fn send(&mut self, message: ws::Message) {
        self.io
            .send(message, &self.codec)
            .await
            .expect("failed to send a frame");
    }

    /// Sends a text frame.
    pub async fn send_text(&mut self, text: &str) {
        self.send(ws::Message::Text(text.to_string().into())).await;
    }

    /// Sends `connection_init`, with `payload` (a JSON object) when given, without waiting for
    /// the router's answer.
    pub async fn send_init(&mut self, payload: Option<&str>) {
        match payload {
            Some(payload) => {
                self.send_text(&format!(
                    r#"{{"type":"connection_init","payload":{payload}}}"#
                ))
                .await
            }
            None => self.send_text(r#"{"type":"connection_init"}"#).await,
        }
    }

    /// Sends `connection_init` and reads frames up to the router's `connection_ack`.
    pub async fn init(&mut self) {
        self.init_with(None).await;
    }

    /// Sends `connection_init` with `payload` (a JSON object) when given, and reads frames up to
    /// the router's `connection_ack`. Returns the `connection_ack` message.
    pub async fn init_with(&mut self, payload: Option<&str>) -> String {
        self.send_init(payload).await;
        loop {
            match self.next_frame().await {
                Some(RawFrame::Text(text)) if text.contains(r#""connection_ack""#) => return text,
                Some(RawFrame::Ping | RawFrame::Pong) => continue,
                other => panic!("expected connection_ack, got {other:?}"),
            }
        }
    }

    /// Sends `subscribe` for `query` with the operation id `id`.
    pub async fn subscribe(&mut self, id: &str, query: &str) {
        let payload = sonic_rs::json!({
            "id": id,
            "type": "subscribe",
            "payload": { "query": query },
        });
        self.send_text(&payload.to_string()).await;
    }

    /// Sends `complete` for the operation `id`.
    pub async fn complete(&mut self, id: &str) {
        self.send_text(&format!(r#"{{"type":"complete","id":"{id}"}}"#))
            .await;
    }

    /// The next frame, or `None` once the connection is gone. Fails the test when nothing
    /// arrives within the client's wait.
    pub async fn next_frame(&mut self) -> Option<RawFrame> {
        let wait = self.wait;
        self.next_frame_within(wait)
            .await
            .unwrap_or_else(|| panic!("the router sent nothing within {wait:?}"))
    }

    /// The next frame within `wait`: `None` when nothing arrived in time, `Some(None)` once the
    /// connection is gone. For asserting that the router stays quiet.
    pub async fn next_frame_within(&mut self, wait: Duration) -> Option<Option<RawFrame>> {
        let received = tokio::time::timeout(wait, self.io.recv(&self.codec))
            .await
            .ok()?;
        match received {
            Ok(frame) => Some(frame.map(RawFrame::from)),
            Err(Either::Right(err)) if err.kind() == ErrorKind::ConnectionReset => Some(None),
            Err(err) => panic!("failed to read a websocket frame: {err:?}"),
        }
    }

    /// The next text frame, skipping pings and pongs. Fails the test on anything else.
    pub async fn next_text(&mut self) -> String {
        loop {
            match self.next_frame().await {
                Some(RawFrame::Text(text)) => return text,
                Some(RawFrame::Ping | RawFrame::Pong) => continue,
                other => panic!("expected a text frame, got {other:?}"),
            }
        }
    }

    /// Reads frames until the router closes the connection, keeping the text frames.
    pub async fn until_close(&mut self) -> RawClose {
        let mut texts = Vec::new();
        loop {
            match self.next_frame().await {
                Some(RawFrame::Text(text)) => texts.push(text),
                Some(RawFrame::Ping | RawFrame::Pong) => continue,
                Some(RawFrame::Close { code, reason }) => {
                    return RawClose {
                        texts,
                        code,
                        reason,
                    }
                }
                None => {
                    return RawClose {
                        texts,
                        code: None,
                        reason: None,
                    }
                }
            }
        }
    }

    /// Reads frames until the router closes the connection. Returns the close code, or `None`
    /// when the connection ended without a close frame or the frame had no code.
    pub async fn close_code(&mut self) -> Option<u16> {
        self.until_close().await.code
    }
}
