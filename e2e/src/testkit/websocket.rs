//! A `graphql-transport-ws` client built on [`TestRouter::ws`] that never answers a ping or a
//! close frame on its own, so it can stay silent, misbehave, and see exactly how the router
//! closes the connection.
//!
//! Every read waits at most [`RawWebSocketClient::WAIT`] and panics after it, so a router that
//! never answers fails the test instead of hanging it.

use std::time::Duration;

use ntex::{
    io::{Io, Sealed},
    ws,
};

use super::{Started, TestRouter};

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
}

impl RawWebSocketClient {
    /// How long a read waits for the router before it fails the test.
    const WAIT: Duration = Duration::from_secs(5);

    /// Opens a connection, sends `connection_init` and waits for the router's `connection_ack`.
    pub async fn connect(router: &TestRouter<Started>) -> Self {
        let (io, codec, _) = tokio::time::timeout(Self::WAIT, router.ws())
            .await
            .expect("the router did not accept the websocket connection in time")
            .into_inner();
        let mut client = Self { io, codec };
        client.send_text(r#"{"type":"connection_init"}"#).await;
        let ack = client.next_text().await;
        assert!(
            ack.contains(r#""connection_ack""#),
            "expected connection_ack, got {ack}"
        );
        client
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
        tokio::time::timeout(Self::WAIT, self.io.recv(&self.codec))
            .await
            .unwrap_or_else(|_| panic!("the router sent nothing within {:?}", Self::WAIT))
            .ok()
            .flatten()
            .map(RawFrame::from)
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
    /// when the connection ended without a close frame.
    pub async fn close_code(&mut self) -> Option<u16> {
        self.until_close().await.code
    }
}
