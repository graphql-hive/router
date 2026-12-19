use subgraphs::start_subgraphs_server;

#[tokio::main]
async fn main() {
    // the client that calls subscription callbacks has no crypto backend of its own
    hive_router::init_rustls_crypto_provider();

    let (server_handle, _shutdown_tx) = start_subgraphs_server(None);

    server_handle
        .await
        .expect("subgraph server failed to start");
}
