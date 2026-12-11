//! An Axum server that runs GraphQL operations on an embedded Hive Router, without the
//! router's own HTTP server.

use std::collections::HashMap;

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hive_router::{config::load_config, sonic_rs, ExecutionRequest, PluginRegistry, Router};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphQLRequest {
    query: Option<String>,
    document_id: Option<String>,
    operation_name: Option<String>,
    // `Option`, so that `null` is taken as it is over HTTP: as nothing
    variables: Option<HashMap<String, sonic_rs::Value>>,
    extensions: Option<HashMap<String, sonic_rs::Value>>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // the router doesn't install a subscriber of its own, its logs go to this one
    tracing_subscriber::fmt::init();

    // TLS needs a crypto provider, and there's one per process, so the application picks it.
    // This installs AWS-LC, the one the router's binary uses
    hive_router::init_rustls_crypto_provider();

    // reads `router.config.yaml`, or the file `ROUTER_CONFIG_FILE_PATH` points to
    let config = load_config(std::env::var("ROUTER_CONFIG_FILE_PATH").ok())?;
    let router = Router::builder(config)
        .plugins(PluginRegistry::new())
        .build()
        .await?;

    let app = axum::Router::new()
        .route("/graphql", post(graphql))
        .route("/ready", get(ready))
        .with_state(router.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:4000").await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;

    // waits for running operations, then stops the router's background tasks, flushes
    // telemetry and runs plugins' `on_shutdown`
    router.shutdown().await;
    Ok(())
}

/// Runs the operation in the request body through the embedded router.
async fn graphql(State(router): State<Router>, headers: HeaderMap, body: Bytes) -> Response {
    let request: GraphQLRequest = match sonic_rs::from_slice(&body) {
        Ok(request) => request,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    };

    let mut execution = match (request.query, request.document_id) {
        // with both, the text is used: under `require_id` the router refuses it
        (Some(query), _) => ExecutionRequest::new(query),
        // a persisted document, by the id in the body
        (None, Some(document_id)) => ExecutionRequest::document_id(document_id),
        // neither: the router looks for an id in `extensions`, and responds with an error
        // when there's none
        (None, None) => ExecutionRequest::default(),
    }
    .variables(request.variables.unwrap_or_default())
    // JWT authentication, header propagation and plugins read these
    .headers(headers);
    if let Some(operation_name) = request.operation_name {
        execution = execution.operation_name(operation_name);
    }
    // persisted document ids (`extensions.persistedQuery.sha256Hash`) and plugins read these
    if let Some(extensions) = request.extensions {
        execution = execution.extensions(extensions);
    }

    // validation errors, failed authorization and timeouts come back as a response, with the
    // status the router's HTTP server would use. `Err` only means there's no response at all
    match router.execute(execution).await {
        Ok(response) => {
            let mut builder = Response::builder().status(response.status);
            for (name, value) in response.headers.iter() {
                builder = builder.header(name, http::HeaderValue::from(value));
            }
            builder
                .body(Body::from(response.body.to_vec()))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(err) => (StatusCode::SERVICE_UNAVAILABLE, err.to_string()).into_response(),
    }
}

/// Ready once the router has loaded its supergraph.
async fn ready(State(router): State<Router>) -> StatusCode {
    if router.is_ready() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}
