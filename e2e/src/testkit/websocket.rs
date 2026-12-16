//! WebSocket peers whose every frame the test controls, for the cases the test subgraphs and
//! the router's own client can't produce.
//!
//! - [`MockWebSocketSubgraph`] is a GraphQL over WebSocket (`graphql-transport-ws`) subgraph
//!   with a slow or refused `connection_ack`, or connections that drop mid-subscription. Every
//!   subscription gets the same events, `{"reviewAdded":{"id":"1"}}`, `{"reviewAdded":{"id":"2"}}`
//!   and so on, whatever its query. Point the router's subgraphs at [`MockWebSocketSubgraph::url`]
//!   and subscribe to `reviewAdded { id }`.
//! - [`RawWebSocketClient`] connects to the router over plain TCP and never answers a ping, so
//!   it can stay silent and see exactly how the router closes the connection.

use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket},
        State, WebSocketUpgrade,
    },
    response::Response,
    Router,
};
use sonic_rs::{JsonValueTrait, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};

/// What a subscription does after it sent its events.
#[derive(Clone, Copy, Debug)]
pub enum StreamEnd {
    /// Sends `complete`.
    Complete,
    /// Closes the connection with this close code.
    Close(u16),
    /// Keeps the subscription open without sending anything more.
    Hold,
}

#[derive(Clone, Debug)]
pub struct MockWebSocketSubgraphBuilder {
    ack_delay: Duration,
    refuse_init_with: Option<u16>,
    events: usize,
    end: StreamEnd,
}

impl Default for MockWebSocketSubgraphBuilder {
    fn default() -> Self {
        Self {
            ack_delay: Duration::ZERO,
            refuse_init_with: None,
            events: 1,
            end: StreamEnd::Complete,
        }
    }
}

impl MockWebSocketSubgraphBuilder {
    /// Waits this long before answering `connection_init` with `connection_ack`.
    pub fn ack_delay(mut self, delay: Duration) -> Self {
        self.ack_delay = delay;
        self
    }

    /// Answers `connection_init` by closing the connection with this close code.
    pub fn refuse_init_with(mut self, code: u16) -> Self {
        self.refuse_init_with = Some(code);
        self
    }

    /// Sends this many events to every subscription, then ends it as `end` says.
    pub fn events(mut self, events: usize, end: StreamEnd) -> Self {
        self.events = events;
        self.end = end;
        self
    }

    pub async fn start(self) -> MockWebSocketSubgraph {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to bind the mock websocket subgraph");
        let addr = listener
            .local_addr()
            .expect("the mock websocket subgraph has a local address");
        let inits = Arc::new(AtomicUsize::new(0));
        let state = MockState {
            behavior: self,
            inits: inits.clone(),
        };
        let app = Router::new().fallback(upgrade).with_state(state);
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("the mock websocket subgraph failed");
        });
        MockWebSocketSubgraph {
            addr,
            inits,
            server,
        }
    }
}

pub struct MockWebSocketSubgraph {
    addr: SocketAddr,
    inits: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

impl MockWebSocketSubgraph {
    pub fn builder() -> MockWebSocketSubgraphBuilder {
        MockWebSocketSubgraphBuilder::default()
    }

    /// The base url to give the router, like `TestRouterBuilder::with_subgraphs_url`. The mock
    /// answers WebSocket upgrades on every path.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// How many `connection_init` messages the mock received.
    pub fn inits(&self) -> usize {
        self.inits.load(Ordering::SeqCst)
    }
}

impl Drop for MockWebSocketSubgraph {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[derive(Clone)]
struct MockState {
    behavior: MockWebSocketSubgraphBuilder,
    inits: Arc<AtomicUsize>,
}

async fn upgrade(State(state): State<MockState>, upgrade: WebSocketUpgrade) -> Response {
    upgrade
        .protocols(["graphql-transport-ws"])
        .on_upgrade(move |socket| serve(socket, state))
}

async fn serve(mut socket: WebSocket, state: MockState) {
    let behavior = &state.behavior;
    while let Some(Ok(message)) = socket.recv().await {
        let Message::Text(text) = message else {
            continue;
        };
        let message: Value = sonic_rs::from_str(&text).expect("the router sent valid json");
        match message["type"].as_str() {
            Some("connection_init") => {
                state.inits.fetch_add(1, Ordering::SeqCst);
                if let Some(code) = behavior.refuse_init_with {
                    close(&mut socket, code).await;
                    return;
                }
                tokio::time::sleep(behavior.ack_delay).await;
                send(&mut socket, r#"{"type":"connection_ack"}"#.to_string()).await;
            }
            Some("ping") => send(&mut socket, r#"{"type":"pong"}"#.to_string()).await,
            Some("subscribe") => {
                let id = message["id"]
                    .as_str()
                    .expect("subscribe has an id")
                    .to_string();
                for event in 1..=behavior.events {
                    send(
                        &mut socket,
                        format!(
                            r#"{{"type":"next","id":"{id}","payload":{{"data":{{"reviewAdded":{{"id":"{event}"}}}}}}}}"#
                        ),
                    )
                    .await;
                }
                match behavior.end {
                    StreamEnd::Complete => {
                        send(&mut socket, format!(r#"{{"type":"complete","id":"{id}"}}"#)).await
                    }
                    StreamEnd::Close(code) => {
                        close(&mut socket, code).await;
                        return;
                    }
                    StreamEnd::Hold => {}
                }
            }
            _ => {}
        }
    }
}

async fn send(socket: &mut WebSocket, text: String) {
    let _ = socket.send(Message::Text(text.into())).await;
}

async fn close(socket: &mut WebSocket, code: u16) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: "closed by the mock subgraph".into(),
        })))
        .await;
}

/// A frame the router sent to a [`RawWebSocketClient`].
#[derive(Debug, PartialEq, Eq)]
pub enum RawFrame {
    Text(String),
    Ping,
    Pong,
    /// A close frame, with its close code when it has one.
    Close(Option<u16>),
}

/// A WebSocket client on a plain TCP connection. It never answers pings or close frames, the
/// test sends and reads every frame itself.
pub struct RawWebSocketClient {
    stream: BufReader<TcpStream>,
}

impl RawWebSocketClient {
    /// Opens a `graphql-transport-ws` connection to the router at `addr` on `path`.
    pub async fn connect(addr: SocketAddr, path: &str) -> Self {
        let mut stream = TcpStream::connect(addr)
            .await
            .expect("failed to connect to the router");
        let upgrade = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Protocol: graphql-transport-ws\r\n\r\n"
        );
        stream
            .write_all(upgrade.as_bytes())
            .await
            .expect("failed to send the upgrade request");
        let mut stream = BufReader::new(stream);
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(
                stream
                    .read_u8()
                    .await
                    .expect("failed to read the upgrade response"),
            );
        }
        let head = String::from_utf8(head).expect("the upgrade response is utf-8");
        assert!(head.starts_with("HTTP/1.1 101"), "upgrade failed: {head}");
        Self { stream }
    }

    /// Sends a text frame. Frames from a client are masked, with an all-zero mask here.
    pub async fn send_text(&mut self, text: &str) {
        let payload = text.as_bytes();
        let mut frame = vec![0x81];
        match payload.len() {
            len @ 0..=125 => frame.push(0x80 | len as u8),
            len => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(len as u16).to_be_bytes());
            }
        }
        frame.extend_from_slice(&[0, 0, 0, 0]);
        frame.extend_from_slice(payload);
        self.stream
            .get_mut()
            .write_all(&frame)
            .await
            .expect("failed to send a frame");
    }

    /// Sends `connection_init` and reads frames up to the router's `connection_ack`.
    pub async fn init(&mut self) {
        self.send_text(r#"{"type":"connection_init"}"#).await;
        loop {
            match self.next_frame().await {
                Some(RawFrame::Text(text)) if text.contains("connection_ack") => return,
                Some(RawFrame::Ping | RawFrame::Pong) => continue,
                other => panic!("expected connection_ack, got {other:?}"),
            }
        }
    }

    /// The next frame, or `None` once the connection is gone.
    pub async fn next_frame(&mut self) -> Option<RawFrame> {
        let opcode = self.stream.read_u8().await.ok()? & 0x0f;
        let len = match self.stream.read_u8().await.ok()? & 0x7f {
            126 => self.stream.read_u16().await.ok()? as usize,
            127 => self.stream.read_u64().await.ok()? as usize,
            len => len as usize,
        };
        let mut payload = vec![0; len];
        self.stream.read_exact(&mut payload).await.ok()?;
        Some(match opcode {
            0x1 => RawFrame::Text(String::from_utf8(payload).expect("text frames are utf-8")),
            0x8 => RawFrame::Close(
                (payload.len() >= 2).then(|| u16::from_be_bytes([payload[0], payload[1]])),
            ),
            0x9 => RawFrame::Ping,
            0xa => RawFrame::Pong,
            other => panic!("unexpected frame opcode {other}"),
        })
    }

    /// Reads frames, text ones included, until the router closes the connection. Returns the close
    /// code, or `None` when the connection ended without a close frame.
    pub async fn close_code(&mut self) -> Option<u16> {
        loop {
            match self.next_frame().await? {
                RawFrame::Close(code) => return code,
                _ => continue,
            }
        }
    }
}
