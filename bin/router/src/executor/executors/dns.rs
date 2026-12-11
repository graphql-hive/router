//! Name lookups for subgraph connections.
//!
//! hyper's default resolver runs every lookup on its own blocking-pool thread. When a burst
//! opens hundreds of connections at once, that's hundreds of threads (each with its own
//! allocator heap) all looking up the same few hostnames. hickory looks names up as plain
//! async tasks and keeps answers for as long as their TTL says.

use std::{
    cell::OnceCell,
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
};

use hickory_resolver::TokioResolver;
use hyper_util::client::legacy::connect::dns::Name;
use tower_service::Service;

thread_local! {
    // one per worker thread, so its sockets and background tasks live on that worker's runtime
    static RESOLVER: OnceCell<Result<TokioResolver, String>> = const { OnceCell::new() };
}

fn resolver() -> Result<TokioResolver, String> {
    RESOLVER.with(|cell| {
        cell.get_or_init(|| {
            TokioResolver::builder_tokio()
                .and_then(|builder| builder.build())
                .map_err(|err| err.to_string())
        })
        .clone()
    })
}

#[derive(Clone, Copy, Default)]
pub struct HickoryResolver;

impl Service<Name> for HickoryResolver {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, io::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let resolver = resolver();
        Box::pin(async move {
            let resolver = resolver.map_err(io::Error::other)?;
            let ips = resolver
                .lookup_ip(name.as_str())
                .await
                .map_err(io::Error::other)?;
            // the connector fills in the port
            let addrs: Vec<SocketAddr> = ips.iter().map(|ip| SocketAddr::new(ip, 0)).collect();
            Ok(addrs.into_iter())
        })
    }
}
