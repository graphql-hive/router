//! A GraphQL over WebSocket (`graphql-transport-ws`) subgraph whose handshake and streams the
//! test scripts: an accepted or refused `connection_init`, and subscriptions that complete,
//! stay open or lose their connection after a number of events.
//!
//! Every subscription gets the same events, `{"reviewAdded":{"id":"1"}}`,
//! `{"reviewAdded":{"id":"2"}}` and so on, whatever its query. Point the router's subgraphs at
//! [`MockWebSocketSubgraph::url`] and subscribe to `reviewAdded { id }`.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use hive_router::executor::executors::graphql_transport_ws::WS_SUBPROTOCOL;
use sonic_rs::{JsonValueTrait, Value};
use tokio::sync::{mpsc, Notify};

/// Starts a subgraph and hands each upgraded connection to the receiver.
/// Dropping the receiver stops the listener.
pub async fn start_subgraph() -> (String, mpsc::Receiver<WebSocket>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel(1);
    let shutdown = tx.clone();
    let app = axum::Router::new().fallback(move |upgrade: WebSocketUpgrade| async move {
        upgrade
            .protocols([WS_SUBPROTOCOL])
            .on_upgrade(move |socket| async move {
                let _ = tx.send(socket).await;
            })
    });
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { shutdown.closed().await })
            .await
            .unwrap();
    });
    (format!("http://{addr}"), rx)
}

/// How the mock answers a connection's `connection_init`.
#[derive(Clone, Copy, Debug)]
pub enum InitReply {
    /// Sends `connection_ack`.
    Ack,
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
    before_events: Option<Arc<Notify>>,
    end: StreamEnd,
}

impl Default for MockWebSocketSubgraphBuilder {
    fn default() -> Self {
        Self {
            init_replies: vec![InitReply::Ack],
            before_events: None,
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

    /// Waits for a notification after receiving `subscribe` and before sending the first event.
    pub fn wait_before_events(mut self, signal: Arc<Notify>) -> Self {
        self.before_events = Some(signal);
        self
    }

    pub async fn start(self) -> MockWebSocketSubgraph {
        let (url, mut sockets) = start_subgraph().await;
        let state = MockState {
            behavior: Arc::new(self),
            record: Arc::default(),
        };
        let record = state.record.clone();
        let server = tokio::spawn(async move {
            while let Some(socket) = sockets.recv().await {
                tokio::spawn(serve(socket, state.clone()));
            }
        });
        MockWebSocketSubgraph {
            url,
            record,
            server,
        }
    }
}

pub struct MockWebSocketSubgraph {
    url: String,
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
        self.url.clone()
    }

    /// How many `connection_init` messages the mock received.
    pub fn inits(&self) -> usize {
        self.record.inits.load(Ordering::SeqCst)
    }

    /// How many `subscribe` messages the mock received across all connections.
    pub fn subscribes(&self) -> usize {
        self.record.subscribes.load(Ordering::SeqCst)
    }

    /// How many subscriptions are open: subscribed, not completed by either side, and on a
    /// connection that is still open.
    pub fn open_subscriptions(&self) -> usize {
        self.record.open_subscriptions.load(Ordering::SeqCst)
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
    subscribes: AtomicUsize,
    open_subscriptions: AtomicUsize,
}

#[derive(Clone)]
struct MockState {
    behavior: Arc<MockWebSocketSubgraphBuilder>,
    record: Arc<Record>,
}

async fn serve(mut socket: WebSocket, state: MockState) {
    let connection = state.record.connections.fetch_add(1, Ordering::SeqCst);
    let replies = &state.behavior.init_replies;
    let init_reply = replies[connection.min(replies.len() - 1)];
    let mut open = OpenSubscriptions::new(&state.record);
    while let Some(Ok(message)) = socket.recv().await {
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => return,
            _ => continue,
        };
        let message: Value = sonic_rs::from_str(&text).expect("the router sent valid json");
        match message["type"].as_str() {
            Some("connection_init") => {
                state.record.inits.fetch_add(1, Ordering::SeqCst);
                match init_reply {
                    InitReply::Ack => {
                        send(&mut socket, r#"{"type":"connection_ack"}"#.to_string()).await;
                    }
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
                state.record.subscribes.fetch_add(1, Ordering::SeqCst);
                if let Some(signal) = &state.behavior.before_events {
                    tokio::time::timeout(Duration::from_secs(10), signal.notified())
                        .await
                        .expect("the test never released the subgraph");
                }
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
