//! A GraphQL over WebSocket (`graphql-transport-ws`) subgraph that can delay or skip
//! `connection_ack` on each connection. Each subscription receives one event with
//! `{"reviewAdded":{"id":"1"}}`, then completes. Point the router's subgraphs at
//! [`MockWebSocketSubgraph::url`] and subscribe to `reviewAdded { id }`.

use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use axum::{
    extract::{
        ws::{Message, WebSocket},
        State, WebSocketUpgrade,
    },
    response::Response,
    Router,
};
use sonic_rs::{json, JsonValueTrait, Value};

/// How the mock answers a connection's `connection_init`.
#[derive(Clone, Copy, Debug)]
pub enum InitReply {
    /// Sends `connection_ack` after this delay.
    Ack(Duration),
    /// Never answers.
    Silent,
}

#[derive(Clone, Debug)]
pub struct MockWebSocketSubgraphBuilder {
    init_replies: Vec<InitReply>,
}

impl Default for MockWebSocketSubgraphBuilder {
    fn default() -> Self {
        Self {
            init_replies: vec![InitReply::Ack(Duration::ZERO)],
        }
    }
}

impl MockWebSocketSubgraphBuilder {
    /// Answers every `connection_init` like this.
    pub fn init_reply(self, reply: InitReply) -> Self {
        self.init_replies([reply])
    }

    /// Answers the first connection's `connection_init` with the first reply, the second
    /// connection's with the second, and so on. The last reply answers every later connection.
    pub fn init_replies(mut self, replies: impl IntoIterator<Item = InitReply>) -> Self {
        self.init_replies = replies.into_iter().collect();
        assert!(
            !self.init_replies.is_empty(),
            "the mock needs at least one init reply"
        );
        self
    }

    pub async fn start(self) -> MockWebSocketSubgraph {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to bind the mock websocket subgraph");
        let addr = listener
            .local_addr()
            .expect("the mock websocket subgraph has a local address");
        let state = MockState {
            behavior: Arc::new(self),
            record: Arc::default(),
        };
        let record = state.record.clone();
        let app = Router::new().fallback(upgrade).with_state(state);
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("the mock websocket subgraph failed");
        });
        MockWebSocketSubgraph {
            addr,
            record,
            server,
        }
    }
}

pub struct MockWebSocketSubgraph {
    addr: SocketAddr,
    record: Arc<Record>,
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
        self.record.inits.load(Ordering::SeqCst)
    }

    /// The close codes of the close frames the router sent, in order. `None` for a close frame
    /// without a code.
    pub fn received_closes(&self) -> Vec<Option<u16>> {
        self.record
            .received_closes
            .lock()
            .expect("the close record is not poisoned")
            .clone()
    }
}

impl Drop for MockWebSocketSubgraph {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[derive(Default)]
struct Record {
    connections: AtomicUsize,
    inits: AtomicUsize,
    received_closes: Mutex<Vec<Option<u16>>>,
}

#[derive(Clone)]
struct MockState {
    behavior: Arc<MockWebSocketSubgraphBuilder>,
    record: Arc<Record>,
}

async fn upgrade(State(state): State<MockState>, upgrade: WebSocketUpgrade) -> Response {
    upgrade
        .protocols(["graphql-transport-ws"])
        .on_upgrade(move |socket| serve(socket, state))
}

async fn serve(mut socket: WebSocket, state: MockState) {
    let connection = state.record.connections.fetch_add(1, Ordering::SeqCst);
    let replies = &state.behavior.init_replies;
    let init_reply = replies[connection.min(replies.len() - 1)];
    while let Some(Ok(message)) = socket.recv().await {
        let text = match message {
            Message::Text(text) => text,
            Message::Close(frame) => {
                state
                    .record
                    .received_closes
                    .lock()
                    .expect("the close record is not poisoned")
                    .push(frame.map(|frame| frame.code));
                return;
            }
            _ => continue,
        };
        let message: Value = sonic_rs::from_str(&text).expect("the router sent valid json");
        match message["type"].as_str() {
            Some("connection_init") => {
                state.record.inits.fetch_add(1, Ordering::SeqCst);
                if let InitReply::Ack(delay) = init_reply {
                    tokio::time::sleep(delay).await;
                    send(&mut socket, r#"{"type":"connection_ack"}"#.to_string()).await;
                }
            }
            Some("ping") => send(&mut socket, r#"{"type":"pong"}"#.to_string()).await,
            Some("subscribe") => {
                let id = message["id"].as_str().expect("subscribe has an id");
                let next = json!({
                    "type": "next",
                    "id": id,
                    "payload": { "data": { "reviewAdded": { "id": "1" } } },
                });
                send(&mut socket, next.to_string()).await;
                send(
                    &mut socket,
                    json!({ "type": "complete", "id": id }).to_string(),
                )
                .await;
            }
            _ => {}
        }
    }
}

async fn send(socket: &mut WebSocket, text: String) {
    let _ = socket.send(Message::Text(text.into())).await;
}
