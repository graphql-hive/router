//! WebSocket peers whose every frame the test controls, for the cases the test subgraphs and
//! the router's own client can't produce.
//!
//! - [`MockWebSocketSubgraph`] is a GraphQL over WebSocket (`graphql-transport-ws`) subgraph
//!   with a slow or refused `connection_ack`, or connections that drop mid-subscription. Every
//!   subscription gets the same events, `{"reviewAdded":{"id":"1"}}`, `{"reviewAdded":{"id":"2"}}`
//!   and so on, whatever its query. Point the router's subgraphs at [`MockWebSocketSubgraph::url`]
//!   and subscribe to `reviewAdded { id }`.
//! - [`RawWebSocketClient`] never answers a ping, so it can stay silent and see exactly how the
//!   router closes the connection.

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
use hive_router::executor::executors::websocket_client;
use ntex::{
    io::{Io, Sealed},
    ws,
};
use sonic_rs::{JsonValueTrait, Value};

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

impl From<ws::Frame> for RawFrame {
    fn from(frame: ws::Frame) -> Self {
        match frame {
            ws::Frame::Text(text) => {
                Self::Text(String::from_utf8(text.to_vec()).expect("text frames are utf-8"))
            }
            ws::Frame::Ping(_) => Self::Ping,
            ws::Frame::Pong(_) => Self::Pong,
            ws::Frame::Close(reason) => Self::Close(reason.map(|reason| reason.code.into())),
            other => panic!("unexpected frame {other:?}"),
        }
    }
}

/// A `graphql-transport-ws` client that never answers pings or close frames, unlike
/// [`TestRouter::ws`](super::TestRouter::ws). The test sends and reads every frame itself.
pub struct RawWebSocketClient {
    io: Io<Sealed>,
    codec: ws::Codec,
}

impl RawWebSocketClient {
    /// Opens a connection to the router at `addr` on `path`.
    pub async fn connect(addr: SocketAddr, path: &str) -> Self {
        let uri = format!("ws://{addr}{path}")
            .parse()
            .expect("a valid websocket url");
        let (io, codec, _) = websocket_client::connect(&uri, None)
            .await
            .expect("failed to connect to the router")
            .into_inner();
        Self { io, codec }
    }

    /// Sends a text frame.
    pub async fn send_text(&mut self, text: &str) {
        self.io
            .send(ws::Message::Text(text.to_string().into()), &self.codec)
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
        let frame = self.io.recv(&self.codec).await.ok()??;
        Some(frame.into())
    }

    /// Reads frames, text ones included, until the router closes the connection. Returns the close
    /// code, or `None` when the connection ended without a close frame.
    pub async fn close_code(&mut self) -> Option<u16> {
        loop {
            if let RawFrame::Close(code) = self.next_frame().await? {
                return code;
            }
        }
    }
}
