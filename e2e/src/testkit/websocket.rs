//! A `graphql-transport-ws` client that leaves ping and close replies to the test.

use std::{io::ErrorKind, net::SocketAddr, time::Duration};

use hive_router::executor::executors::websocket_client;
use ntex::{
    codec::Encoder,
    io::{Io, Sealed},
    util::Either,
    ws,
};
use tokio::time::timeout;

/// How a connection ended, from [`RawWebSocketClient::until_close`].
#[derive(Debug)]
pub struct RawClose {
    /// The text frames the router sent before it closed the connection, in order.
    pub texts: Vec<String>,
    pub code: u16,
    /// The close reason, when the close frame had one.
    pub reason: Option<String>,
}

pub struct RawWebSocketClient {
    io: Io<Sealed>,
    codec: ws::Codec,
    wait: Duration,
}

impl RawWebSocketClient {
    pub fn new(connection: ws::WsConnection<Sealed>, wait: Duration) -> Self {
        let (io, codec, _) = connection.into_inner();
        Self { io, codec, wait }
    }

    /// Opens a connection to a real server without [`TestRouter::ws`](super::TestRouter::ws).
    pub async fn connect(addr: SocketAddr) -> Self {
        let uri = format!("ws://{addr}/graphql").parse().unwrap();
        let wait = Duration::from_secs(5);
        let connection = timeout(wait, websocket_client::connect(&uri, None))
            .await
            .expect("the router did not accept the websocket connection in time")
            .expect("failed to connect to the router");
        Self::new(connection, wait)
    }

    /// Sends a frame.
    pub async fn send(&mut self, message: ws::Message) {
        timeout(self.wait, self.io.send(message, &self.codec))
            .await
            .expect("the websocket did not send a frame in time")
            .expect("failed to send a frame");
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
        assert!(ack.contains(r#""connection_ack""#), "{ack}");
        ack
    }

    /// Sends `subscribe` for `query` with the operation id `id`.
    pub async fn subscribe(&mut self, id: &str, query: &str) {
        let payload = sonic_rs::json!({
            "id": id,
            "type": "subscribe",
            "payload": { "query": query },
        });
        self.send(ws::Message::Text(payload.to_string().into()))
            .await;
    }

    async fn recv(&mut self) -> Option<ws::Frame> {
        match self.io.recv(&self.codec).await {
            Ok(frame) => frame,
            Err(Either::Right(err)) if err.kind() == ErrorKind::ConnectionReset => None,
            Err(err) => panic!("failed to read a websocket frame: {err:?}"),
        }
    }

    /// The next frame, or `None` once the connection is gone. Fails the test when nothing
    /// arrives within the client's wait.
    pub async fn next_frame(&mut self) -> Option<ws::Frame> {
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
                    Some(ws::Frame::Text(text)) => {
                        return String::from_utf8(text.to_vec()).unwrap()
                    }
                    Some(ws::Frame::Ping(_) | ws::Frame::Pong(_)) => continue,
                    other => panic!("expected a text frame, got {other:?}"),
                }
            }
        })
        .await
        .expect("the router did not send a text frame in time")
    }

    /// Reads frames until the router sends a close code, keeping the text frames.
    pub async fn until_close(&mut self) -> RawClose {
        timeout(self.wait, async {
            let mut texts = Vec::new();
            loop {
                match self.recv().await {
                    Some(ws::Frame::Text(text)) => {
                        texts.push(String::from_utf8(text.to_vec()).unwrap())
                    }
                    Some(ws::Frame::Ping(_) | ws::Frame::Pong(_)) => continue,
                    Some(ws::Frame::Close(Some(reason))) => {
                        return RawClose {
                            texts,
                            code: reason.code.into(),
                            reason: reason.description,
                        }
                    }
                    other => panic!("expected a close code, got {other:?}"),
                }
            }
        })
        .await
        .expect("the router did not send a close frame in time")
    }
}
