//! A `graphql-transport-ws` client for test routers and real servers that never answers a ping or a
//! close frame on its own, so it can stay silent, misbehave, and see exactly how the router
//! closes the connection.
//!
//! Every read waits at most the configured duration and panics after it, so a router that
//! never answers fails the test instead of hanging it.

use std::{io::ErrorKind, net::SocketAddr, time::Duration};

use futures::StreamExt;
use hive_router::{
    executor::executors::{
        graphql_transport_ws::SubscribePayload,
        websocket_client::{self, Initialized, WsClient, WsClientError},
    },
    GraphQLError,
};
use ntex::{
    codec::Encoder,
    io::{Io, Sealed},
    util::Either,
    ws,
};
use tokio::time::timeout;

use super::{Started, TestRouter};

/// Subscribes and expects a single operation error followed by the end of the stream.
pub async fn subscribe_expect_error(
    client: &mut WsClient<Initialized>,
    payload: SubscribePayload,
) -> Vec<GraphQLError> {
    timeout(Duration::from_secs(5), async {
        let mut stream = client
            .subscribe(payload, None)
            .await
            .expect("failed to subscribe");
        let Some(Err(WsClientError::Operation(errors))) = stream.next().await else {
            panic!("expected a WebSocket operation error");
        };
        assert!(
            stream.next().await.is_none(),
            "expected the stream to complete"
        );
        errors
    })
    .await
    .expect("the rejected operation did not end in time")
}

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
    /// How long a read waits for the router before it fails the test, unless overridden.
    const WAIT: Duration = Duration::from_secs(5);

    fn new(connection: ws::WsConnection<Sealed>, wait: Duration) -> Self {
        let (io, codec, _) = connection.into_inner();
        Self { io, codec, wait }
    }

    /// Opens a connection without sending `connection_init`.
    pub async fn open(router: &TestRouter<Started>, wait: Duration) -> Self {
        let connection = timeout(wait, router.ws())
            .await
            .expect("the router did not accept the websocket connection in time");
        Self::new(connection, wait)
    }

    /// Opens a connection, sends `connection_init` and waits for the router's `connection_ack`.
    pub async fn connect(router: &TestRouter<Started>) -> Self {
        let mut client = Self::open(router, Self::WAIT).await;
        client.init().await;
        client
    }

    /// Opens a connection to a real server without [`TestRouter::ws`](super::TestRouter::ws).
    pub async fn connect_addr(addr: SocketAddr) -> Self {
        let uri = format!("ws://{addr}/graphql").parse().unwrap();
        let connection = timeout(Self::WAIT, websocket_client::connect(&uri, None))
            .await
            .expect("the router did not accept the websocket connection in time")
            .expect("failed to connect to the router");
        Self::new(connection, Self::WAIT)
    }

    /// Sends a frame.
    pub async fn send(&mut self, message: ws::Message) {
        timeout(self.wait, self.io.send(message, &self.codec))
            .await
            .expect("the websocket did not send a frame in time")
            .expect("failed to send a frame");
    }

    /// Sends a text frame.
    pub async fn send_text(&mut self, text: &str) {
        self.send(ws::Message::Text(text.to_string().into())).await;
    }

    /// Writes several frames together without flushing between them.
    pub async fn send_batch(&mut self, messages: impl IntoIterator<Item = ws::Message>) {
        self.io
            .with_write_src(|buf| {
                for message in messages {
                    self.codec.encode(message, buf).unwrap();
                }
            })
            .unwrap();
        self.io.flush(true).await.unwrap();
    }

    /// Sends `connection_init`, optionally with a JSON object as its payload, without waiting
    /// for the router's answer. This lets tests send other frames while a hook is pending.
    pub async fn send_init(&mut self, payload: Option<&str>) {
        let text = match payload {
            Some(payload) => format!(r#"{{"type":"connection_init","payload":{payload}}}"#).into(),
            None => r#"{"type":"connection_init"}"#.into(),
        };
        self.send(ws::Message::Text(text)).await;
    }

    /// Sends `connection_init` and reads frames up to the router's `connection_ack`.
    pub async fn init(&mut self) {
        self.init_with(None).await;
    }

    /// Sends `connection_init` with the optional JSON payload and returns the acknowledgement.
    pub async fn init_with(&mut self, payload: Option<&str>) -> String {
        self.send_init(payload).await;
        let ack = self.next_text().await;
        assert!(
            ack.contains(r#""connection_ack""#),
            "expected connection_ack, got {ack}"
        );
        ack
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

    async fn recv(&mut self) -> Option<RawFrame> {
        match self.io.recv(&self.codec).await {
            Ok(frame) => frame.map(RawFrame::from),
            Err(Either::Right(err)) if err.kind() == ErrorKind::ConnectionReset => None,
            Err(err) => panic!("failed to read a websocket frame: {err:?}"),
        }
    }

    /// The next frame, or `None` once the connection is gone. Fails the test when nothing
    /// arrives within the client's wait.
    pub async fn next_frame(&mut self) -> Option<RawFrame> {
        timeout(self.wait, self.recv())
            .await
            .expect("the router sent nothing in time")
    }

    /// Fails if the router sends a frame or disconnects during `wait`.
    pub async fn assert_silent_for(&mut self, wait: Duration) {
        timeout(wait, self.recv())
            .await
            .expect_err("expected the connection to stay open and silent");
    }

    /// The next text frame, skipping pings and pongs. Fails the test on anything else.
    pub async fn next_text(&mut self) -> String {
        timeout(self.wait, async {
            loop {
                match self.recv().await {
                    Some(RawFrame::Text(text)) => return text,
                    Some(RawFrame::Ping | RawFrame::Pong) => continue,
                    other => panic!("expected a text frame, got {other:?}"),
                }
            }
        })
        .await
        .expect("the router did not send a text frame in time")
    }

    /// Reads frames until the router closes the connection, keeping the text frames.
    pub async fn until_close(&mut self) -> RawClose {
        timeout(self.wait, async {
            let mut texts = Vec::new();
            loop {
                match self.recv().await {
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
        })
        .await
        .expect("the router did not close the connection in time")
    }
}
