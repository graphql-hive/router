pub mod accounts;
pub mod books;
pub mod catalog;
pub mod content;
pub mod favorites;
pub mod graphql_with_subscriptions;
pub mod inventory;
pub mod monolith;
pub mod petsearch;
pub mod products;
pub mod ranking;
pub mod reviews;
pub mod search;

use std::{
    future::Future,
    sync::{atomic::AtomicUsize, Arc},
};

use async_graphql_axum::{GraphQL, GraphQLSubscription};
use axum::{
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post_service},
    Router,
};
use tokio::{
    net::TcpListener,
    sync::oneshot::{self, Sender},
    task::JoinHandle,
};

async fn delay_middleware(req: Request, next: Next) -> Response {
    let delay_ms: Option<u64> = std::env::var("SUBGRAPH_DELAY_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|d| *d != 0);

    if let Some(delay_ms) = delay_ms {
        tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;
    }

    next.run(req).await
}

async fn add_subgraph_header(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let subgraph_name = path.trim_start_matches('/').to_string();

    let mut response = next.run(req).await;

    if !subgraph_name.is_empty() && subgraph_name != "health" {
        if let Ok(header_value) = subgraph_name.parse() {
            response.headers_mut().insert("x-subgraph", header_value);
        }
    }

    response
}

async fn health_check_handler() -> impl IntoResponse {
    StatusCode::OK
}

pub fn start_subgraphs_server(port: Option<u16>) -> (JoinHandle<()>, Sender<()>) {
    let host = std::env::var("HOST").unwrap_or("0.0.0.0".to_owned());
    let port = port
        .map(|v| v.to_string())
        .unwrap_or(std::env::var("PORT").unwrap_or("4200".to_owned()));

    println!("Starting server on http://{}:{}", host, port);

    serve_subgraphs(async move {
        TcpListener::bind(&format!("{}:{}", host, port))
            .await
            .unwrap()
    })
}

/// Like [`start_subgraphs_server`], on a listener that's bound already: its port can't be taken by
/// another process before the server starts.
pub fn start_subgraphs_server_on(listener: std::net::TcpListener) -> (JoinHandle<()>, Sender<()>) {
    serve_subgraphs(async move {
        listener.set_nonblocking(true).unwrap();
        TcpListener::from_std(listener).unwrap()
    })
}

fn serve_subgraphs(
    listener: impl Future<Output = TcpListener> + Send + 'static,
) -> (JoinHandle<()>, Sender<()>) {
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let (mut app, _) = subgraphs_app(HTTPStreamingSubscriptionProtocol::default());
    app = app.route("/health", get(health_check_handler));

    let server_handle = tokio::spawn(async move {
        axum::serve(listener.await, app)
            .with_graceful_shutdown(async {
                shutdown_rx.await.ok();
                println!("Graceful shutdown signal received.");
            })
            .await
            .expect("failed to start subgraphs server");
    });

    (server_handle, shutdown_tx)
}

/// The protocol to use for GraphQL subscriptions over HTTP streaming.
/// It is purely the streaming HTTP protocol, other subscription protocols
/// are handled automatically through HTTP negotiation (like websocket upgrades
/// or http callbacks).
#[derive(Clone, Default)]
pub enum HTTPStreamingSubscriptionProtocol {
    #[default]
    PreferMultipartFallbackSse,
    MultipartOnly,
    SseOnly,
}

pub fn subgraphs_app(
    subscriptions_protocol: HTTPStreamingSubscriptionProtocol,
) -> (Router<()>, Arc<AtomicUsize>) {
    let accounts_schema = accounts::get_subgraph();
    let inventory_schema = inventory::get_subgraph();
    let products_schema = products::get_subgraph();
    let (reviews_schema, active_subscriptions) = reviews::get_subgraph();
    let router = Router::new()
        .route_service(
            "/accounts/ws",
            GraphQLSubscription::new(accounts_schema.clone()),
        )
        .route("/accounts", post_service(GraphQL::new(accounts_schema)))
        .route("/books", post_service(GraphQL::new(books::get_subgraph())))
        .route_service(
            "/inventory/ws",
            GraphQLSubscription::new(inventory_schema.clone()),
        )
        .route("/inventory", post_service(GraphQL::new(inventory_schema)))
        .route_service(
            "/products/ws",
            GraphQLSubscription::new(products_schema.clone()),
        )
        .route("/products", post_service(GraphQL::new(products_schema)))
        .route_service(
            "/reviews/ws",
            GraphQLSubscription::new(reviews_schema.clone()),
        )
        .route(
            "/reviews",
            post_service(graphql_with_subscriptions::GraphQL::new(
                reviews_schema,
                subscriptions_protocol,
            )),
        )
        .route(
            "/monolith",
            post_service(GraphQL::new(monolith::get_schema())),
        )
        .route(
            "/search",
            post_service(GraphQL::new(search::get_subgraph())),
        )
        .route(
            "/catalog",
            post_service(GraphQL::new(catalog::get_subgraph())),
        )
        .route(
            "/ranking",
            post_service(GraphQL::new(ranking::get_subgraph())),
        )
        .route(
            "/content",
            post_service(GraphQL::new(content::get_subgraph())),
        )
        .route(
            "/favorites",
            post_service(GraphQL::new(favorites::get_subgraph())),
        )
        .route(
            "/petsearch",
            post_service(GraphQL::new(petsearch::get_subgraph())),
        )
        .route_layer(middleware::from_fn(add_subgraph_header))
        .route_layer(middleware::from_fn(delay_middleware));
    (router, active_subscriptions)
}
