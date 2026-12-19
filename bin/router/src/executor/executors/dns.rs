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
    config::{ResolverConfig, ResolverOpts},
    net::runtime::TokioRuntimeProvider,
    proto::{
        op::Query,
        rr::{Name as DnsName, RecordType},
    },
    system_conf::read_system_conf,
    Hosts, TokioResolver,
};
use hyper_util::client::legacy::connect::dns::Name;
use tower_service::Service;

// read once, like the rest of the system config
static HOSTS: LazyLock<Hosts> = LazyLock::new(|| Hosts::from_system().unwrap_or_default());

thread_local! {
    // one per worker thread, so its sockets and background tasks live on that worker's runtime
    static RESOLVER: OnceCell<TokioResolver> = const { OnceCell::new() };
}

/// Builds the thread's resolver on first use. A failed build isn't kept, so a broken
/// resolv.conf only fails lookups until it's fixed, not for the life of the worker.
fn resolver() -> io::Result<TokioResolver> {
    RESOLVER.with(|cell| {
        if let Some(resolver) = cell.get() {
            return Ok(resolver.clone());
        }
        // ponytail: retries the build on every lookup while it fails, add a backoff if a
        // broken resolv.conf ever shows up in a profile
        let built = build_resolver()?;
        Ok(cell.get_or_init(|| built).clone())
    })
}

fn build_resolver() -> io::Result<TokioResolver> {
    let (config, options) = read_system_conf().map_err(io::Error::other)?;
    resolver_from(config, options)
}

fn resolver_from(config: ResolverConfig, options: ResolverOpts) -> io::Result<TokioResolver> {
    let (domain, search, mut name_servers) = config.into_parts();
    // hickory asks two nameservers at once, so a fallback's "no such name" could beat the
    // primary's real answer. Only the first nameserver gets the last word on a missing name,
    // the others can still answer when it's down.
    for server in name_servers.iter_mut().skip(1) {
        server.trust_negative_responses = false;
    }
    TokioResolver::builder_with_config(
        ResolverConfig::from_parts(domain, search, name_servers),
        TokioRuntimeProvider::default(),
    )
    .with_options(options)
    .build()
    .map_err(io::Error::other)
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
            let ips = resolver?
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

    use std::{net::Ipv4Addr, sync::Arc, time::Duration};

    use hickory_resolver::{
        config::NameServerConfig,
        proto::{
            op::{Message, ResponseCode},
            rr::{rdata::A, RData, Record},
        },
    };
    use tokio::net::UdpSocket;

    const SUBGRAPH_IP: Ipv4Addr = Ipv4Addr::new(10, 1, 2, 3);

    enum Reply {
        /// reads queries and never answers, like a nameserver that's down
        Never,
        Address(Duration),
        NoSuchName,
    }

    /// A nameserver on a local port that gives every query the same reply.
    async fn nameserver(reply: Reply) -> NameServerConfig {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let port = socket.local_addr().unwrap().port();
        let reply = Arc::new(reply);
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            loop {
                let (len, from) = socket.recv_from(&mut buf).await.unwrap();
                let request = Message::from_vec(&buf[..len]).unwrap();
                let (socket, reply) = (socket.clone(), reply.clone());
                tokio::spawn(async move {
                    let query = request.queries[0].clone();
                    let mut response =
                        Message::response(request.metadata.id, request.metadata.op_code);
                    response.metadata.recursion_desired = true;
                    response.metadata.recursion_available = true;
                    match *reply {
                        Reply::Never => return,
                        Reply::NoSuchName => {
                            response.metadata.response_code = ResponseCode::NXDomain
                        }
                        Reply::Address(delay) => {
                            tokio::time::sleep(delay).await;
                            if query.query_type() == RecordType::A {
                                response.add_answer(Record::from_rdata(
                                    query.name().clone(),
                                    60,
                                    RData::A(A(SUBGRAPH_IP)),
                                ));
                            }
                        }
                    }
                    response.add_query(query);
                    let bytes = response.to_vec().unwrap();
                    socket.send_to(&bytes, from).await.unwrap();
                });
            }
        });
        let mut config = NameServerConfig::udp("127.0.0.1".parse().unwrap());
        config.connections[0].port = port;
        config
    }

    async fn resolve(name_servers: Vec<NameServerConfig>) -> io::Result<Vec<IpAddr>> {
        let mut options = ResolverOpts::default();
        options.timeout = Duration::from_secs(1);
        options.attempts = 1;
        let resolver = resolver_from(
            ResolverConfig::from_parts(None, vec![], name_servers),
            options,
        )?;
        let ips = resolver
            .lookup_ip("products.internal.")
            .await
            .map_err(io::Error::other)?;
        Ok(ips.iter().collect())
    }

    #[tokio::test]
    async fn answers_when_the_first_nameserver_is_down() {
        let name_servers = vec![
            nameserver(Reply::Never).await,
            nameserver(Reply::Address(Duration::ZERO)).await,
        ];
        assert_eq!(
            resolve(name_servers).await.unwrap(),
            vec![IpAddr::V4(SUBGRAPH_IP)]
        );
    }

    #[tokio::test]
    async fn fallback_no_such_name_does_not_beat_the_first_nameserver() {
        let name_servers = vec![
            nameserver(Reply::Address(Duration::from_millis(100))).await,
            nameserver(Reply::NoSuchName).await,
        ];
        assert_eq!(
            resolve(name_servers).await.unwrap(),
            vec![IpAddr::V4(SUBGRAPH_IP)]
        );
    }
}
