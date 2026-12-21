//! A GraphQL over WebSocket (`graphql-transport-ws`) subgraph whose handshake and streams the
//! test scripts: a slow, missing or refused `connection_ack`, and subscriptions that complete,
//! stay open or lose their connection after a number of events.
//!
//! Every subscription gets the same events, `{"reviewAdded":{"id":"1"}}`,
//! `{"reviewAdded":{"id":"2"}}` and so on, whatever its query. Point the router's subgraphs at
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
        ws::{CloseFrame, Message, WebSocket},
        State, WebSocketUpgrade,
    },
    response::Response,
    Router,
};
use sonic_rs::{JsonValueTrait, Value};

/// How the mock answers a connection's `connection_init`.
#[derive(Clone, Copy, Debug)]
pub enum InitReply {
    /// Sends `connection_ack` after this delay.
    Ack(Duration),
    /// Never answers.
    Silent,
    /// Closes the connection with this close code.
    Close(u16),
}

/// What a subscription does after it sent its events.
#[derive(Clone, Copy, Debug)]
pub enum StreamEnd {
    /// Sends `complete`.
    Complete,
    /// Sends `error` with this JSON array of GraphQL errors.
    Error(&'static str),
    /// Closes the connection with this close code.
    Close(u16),
    /// Keeps the subscription open without sending anything more.
    Hold,
}

#[derive(Clone, Debug)]
pub struct MockWebSocketSubgraphBuilder {
    init_replies: Vec<InitReply>,
    events: usize,
    end: StreamEnd,
}

impl Default for MockWebSocketSubgraphBuilder {
    fn default() -> Self {
        Self {
            init_replies: vec![InitReply::Ack(Duration::ZERO)],
            events: 1,
            end: StreamEnd::Complete,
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

    /// How many subscriptions are open: subscribed, not completed by either side, and on a
    /// connection that is still open.
    pub fn open_subscriptions(&self) -> usize {
        self.record.open_subscriptions.load(Ordering::SeqCst)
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
    open_subscriptions: AtomicUsize,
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
    let mut open = OpenSubscriptions::new(&state.record);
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
                match init_reply {
                    InitReply::Ack(delay) => {
                        tokio::time::sleep(delay).await;
                        send(&mut socket, r#"{"type":"connection_ack"}"#.to_string()).await;
                    }
                    InitReply::Silent => {}
                    InitReply::Close(code) => {
                        close(&mut socket, code).await;
                        return;
                    }
                }
            }
            Some("ping") => send(&mut socket, r#"{"type":"pong"}"#.to_string()).await,
            Some("complete") => open.remove(),
            Some("subscribe") => {
                let id = message["id"]
                    .as_str()
                    .expect("subscribe has an id")
                    .to_string();
                open.add();
                for event in 1..=state.behavior.events {
                    send(
                        &mut socket,
                        format!(
                            r#"{{"type":"next","id":"{id}","payload":{{"data":{{"reviewAdded":{{"id":"{event}"}}}}}}}}"#
                        ),
                    )
                    .await;
                }
                match state.behavior.end {
                    StreamEnd::Complete => {
                        open.remove();
                        send(&mut socket, format!(r#"{{"type":"complete","id":"{id}"}}"#)).await
                    }
                    StreamEnd::Error(payload) => {
                        open.remove();
                        send(
                            &mut socket,
                            format!(r#"{{"type":"error","id":"{id}","payload":{payload}}}"#),
                        )
                        .await;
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

/// The subscriptions open on one connection, all counted closed once the connection ends.
struct OpenSubscriptions<'a> {
    record: &'a Record,
    open: usize,
}

impl<'a> OpenSubscriptions<'a> {
    fn new(record: &'a Record) -> Self {
        Self { record, open: 0 }
    }

    fn add(&mut self) {
        self.open += 1;
        self.record
            .open_subscriptions
            .fetch_add(1, Ordering::SeqCst);
    }

    fn remove(&mut self) {
        if self.open == 0 {
            return;
        }
        self.open -= 1;
        self.record
            .open_subscriptions
            .fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for OpenSubscriptions<'_> {
    fn drop(&mut self) {
        self.record
            .open_subscriptions
            .fetch_sub(self.open, Ordering::SeqCst);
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
