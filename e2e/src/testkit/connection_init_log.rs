//! A subgraph that serves GraphQL over WebSocket and keeps the `connection_init` payload of every
//! connection, which the request log of [`super::TestSubgraphs`] can't see.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use async_graphql::{http::ALL_WEBSOCKET_PROTOCOLS, Data, Executor};
use async_graphql_axum::{GraphQLProtocol, GraphQLWebSocket};
use axum::{
    extract::{State, WebSocketUpgrade},
    response::IntoResponse,
    routing::get,
    Router,
};
use axum_server::Handle;

type Inits = Arc<Mutex<Vec<serde_json::Value>>>;

struct LogState<E> {
    executor: E,
    inits: Inits,
}

pub struct ConnectionInitLog {
    addr: SocketAddr,
    inits: Inits,
    handle: Handle<SocketAddr>,
}

impl ConnectionInitLog {
    /// Serves `executor` over WebSocket at `path`, for example `/reviews/ws`.
    pub async fn start<E: Executor>(path: &str, executor: E) -> Self {
        let inits = Inits::default();
        let state = Arc::new(LogState {
            executor,
            inits: inits.clone(),
        });
        let app = Router::new()
            .route(path, get(upgrade::<E>))
            .with_state(state);
        let handle = Handle::new();
        let server =
            axum_server::bind(SocketAddr::from(([127, 0, 0, 1], 0))).handle(handle.clone());
        tokio::spawn(async move {
            server
                .serve(app.into_make_service())
                .await
                .expect("failed to start the WebSocket subgraph");
        });
        let addr = tokio::time::timeout(std::time::Duration::from_secs(5), handle.listening())
            .await
            .expect("the WebSocket subgraph should start within 5s")
            .expect("failed to get the WebSocket subgraph address");
        Self {
            addr,
            inits,
            handle,
        }
    }

    /// The server's base URL, like `http://127.0.0.1:1234`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The `connection_init` payload of every connection so far, in the order they came in.
    pub fn inits(&self) -> Vec<serde_json::Value> {
        self.inits.lock().expect("inits lock poisoned").clone()
    }
}

impl Drop for ConnectionInitLog {
    fn drop(&mut self) {
        self.handle.graceful_shutdown(None);
    }
}

async fn upgrade<E: Executor>(
    State(state): State<Arc<LogState<E>>>,
    protocol: GraphQLProtocol,
    upgrade: WebSocketUpgrade,
) -> impl IntoResponse {
    upgrade
        .protocols(ALL_WEBSOCKET_PROTOCOLS)
        .on_upgrade(move |stream| {
            let inits = state.inits.clone();
            GraphQLWebSocket::new(stream, state.executor.clone(), protocol)
                .on_connection_init(move |payload| async move {
                    inits.lock().expect("inits lock poisoned").push(payload);
                    Ok(Data::default())
                })
                .serve()
        })
}
