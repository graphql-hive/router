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
    net::{IpAddr, SocketAddr},
    pin::Pin,
    str::FromStr,
    sync::Arc,
    task::{Context, Poll},
};

use hickory_resolver::{
    config::ServerOrderingStrategy,
    proto::{
        op::Query,
        rr::{Name as DnsName, RecordType},
    },
    Hosts, TokioResolver,
};
use hyper_util::client::legacy::connect::dns::Name;
use tower_service::Service;

#[derive(Clone)]
struct Lookup {
    resolver: TokioResolver,
    hosts: Arc<Hosts>,
}

thread_local! {
    // one per worker thread, so its sockets and background tasks live on that worker's runtime
    static LOOKUP: OnceCell<Lookup> = const { OnceCell::new() };
}

/// Builds the thread's resolver on first use. A failed build isn't kept, so a broken
/// resolv.conf only fails lookups until it's fixed, not for the life of the worker.
fn lookup() -> io::Result<Lookup> {
    LOOKUP.with(|cell| {
        if let Some(lookup) = cell.get() {
            return Ok(lookup.clone());
        }
        // ponytail: retries the build on every lookup while it fails, add a backoff if a
        // broken resolv.conf ever shows up in a profile
        let built = build()?;
        Ok(cell.get_or_init(|| built).clone())
    })
}

fn build() -> io::Result<Lookup> {
    let mut builder = TokioResolver::builder_tokio().map_err(io::Error::other)?;
    let options = builder.options_mut();
    // ask nameservers one at a time, in resolv.conf order, like the system resolver does.
    // asking two at once lets a fallback's "no such name" beat the primary's real answer
    options.server_ordering_strategy = ServerOrderingStrategy::UserProvidedOrder;
    options.num_concurrent_reqs = 1;
    Ok(Lookup {
        resolver: builder.build().map_err(io::Error::other)?,
        hosts: Arc::new(Hosts::from_system().unwrap_or_default()),
    })
}

/// Addresses /etc/hosts has for `name`, if any. A hosts entry wins over DNS completely, like
/// with the system resolver. hickory checks the file per address family, so a name pinned to
/// an IPv4 address would still pick up an IPv6 address from DNS, and that one goes first.
fn pinned_addrs(hosts: &Hosts, name: &str) -> Option<Vec<IpAddr>> {
    let name = DnsName::from_str(name).ok()?;
    let addrs: Vec<IpAddr> = [RecordType::A, RecordType::AAAA]
        .into_iter()
        .filter_map(|record_type| {
            hosts.lookup_static_host(&Query::query(name.clone(), record_type))
        })
        .flat_map(|found| {
            found
                .answers()
                .iter()
                .filter_map(|record| record.data.ip_addr())
                .collect::<Vec<_>>()
        })
        .collect();
    (!addrs.is_empty()).then_some(addrs)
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
        let lookup = lookup();
        Box::pin(async move {
            let lookup = lookup?;
            let ips = match pinned_addrs(&lookup.hosts, name.as_str()) {
                Some(ips) => ips,
                None => lookup
                    .resolver
                    .lookup_ip(name.as_str())
                    .await
                    .map_err(io::Error::other)?
                    .iter()
                    .collect(),
            };
            // the connector fills in the port
            let addrs: Vec<SocketAddr> = ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect();
            Ok(addrs.into_iter())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_entry_wins_over_dns_for_both_families() {
        let mut hosts = Hosts::default();
        hosts
            .read_hosts_conf(
                "10.0.0.7 products.example.com\n::1 both.local\n127.0.0.1 both.local\n".as_bytes(),
            )
            .unwrap();

        // pinned to IPv4 only: no AAAA lookup, so DNS can't add an IPv6 address
        assert_eq!(
            pinned_addrs(&hosts, "products.example.com"),
            Some(vec!["10.0.0.7".parse::<IpAddr>().unwrap()])
        );
        assert_eq!(
            pinned_addrs(&hosts, "both.local"),
            Some(vec![
                "127.0.0.1".parse::<IpAddr>().unwrap(),
                "::1".parse::<IpAddr>().unwrap()
            ])
        );
        assert_eq!(pinned_addrs(&hosts, "reviews.example.com"), None);
    }
}
