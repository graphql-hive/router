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
    sync::LazyLock,
    task::{Context, Poll},
};

use hickory_resolver::{
    proto::{
        op::Query,
        rr::{Name as DnsName, RecordType},
    },
    Hosts, TokioResolver,
};
use hyper_util::client::legacy::connect::dns::Name;
use tower_service::Service;

// read once, like the rest of the system config
static HOSTS: LazyLock<Hosts> = LazyLock::new(|| Hosts::from_system().unwrap_or_default());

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

/// Addresses /etc/hosts has for `name`, if any. A hosts entry wins over DNS completely, like
/// with the system resolver. hickory checks the file per address family and answers
/// `localhost` with ::1 too, so a name pinned to an IPv4 address would still get an IPv6
/// address, and that one goes first.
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

fn with_connector_port(ips: impl IntoIterator<Item = IpAddr>) -> std::vec::IntoIter<SocketAddr> {
    // the connector fills in the port
    let addrs: Vec<SocketAddr> = ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect();
    addrs.into_iter()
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
        // hosts file first, so pinned names work even when resolv.conf is broken
        if let Some(ips) = pinned_addrs(&HOSTS, name.as_str()) {
            return Box::pin(std::future::ready(Ok(with_connector_port(ips))));
        }
        let resolver = resolver();
        Box::pin(async move {
            let resolver = resolver.map_err(io::Error::other)?;
            let ips = resolver
                .lookup_ip(name.as_str())
                .await
                .map_err(io::Error::other)?;
            Ok(with_connector_port(ips.iter()))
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

    #[test]
    fn localhost_pinned_to_ipv4_gets_no_ipv6_address() {
        let mut hosts = Hosts::default();
        hosts
            .read_hosts_conf("127.0.0.1 localhost\n::1 ip6-localhost\n".as_bytes())
            .unwrap();
        assert_eq!(
            pinned_addrs(&hosts, "localhost"),
            Some(vec!["127.0.0.1".parse::<IpAddr>().unwrap()])
        );
    }
}
