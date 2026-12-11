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
    sync::{Arc, LazyLock},
    task::{Context, Poll},
};

use hickory_resolver::{
    config::{ResolverConfig, ResolverOpts},
    net::{runtime::TokioRuntimeProvider, DnsError, NetError},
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
    static NAMESERVERS: OnceCell<Nameservers> = const { OnceCell::new() };
}

/// Builds the thread's resolvers on first use. A failed build isn't kept, so a broken
/// resolv.conf only fails lookups until it's fixed, not for the life of the worker.
fn nameservers() -> io::Result<Nameservers> {
    NAMESERVERS.with(|cell| {
        if let Some(nameservers) = cell.get() {
            return Ok(nameservers.clone());
        }
        // ponytail: retries the build on every lookup while it fails, add a backoff if a
        // broken resolv.conf ever shows up in a profile
        let (config, options) = read_system_conf().map_err(io::Error::other)?;
        let built = Nameservers::new(config, options)?;
        Ok(cell.get_or_init(|| built).clone())
    })
}

/// The nameservers from resolv.conf, asked in order like the system resolver does.
///
/// A single hickory resolver races its nameservers: whichever answers first wins, so a fast
/// fallback with a different view (split-horizon DNS) can hand out its own address or "no
/// records" before the primary answers. And it can't fail over in order either, since a
/// server's timeout is as long as the whole lookup. So each nameserver gets its own resolver
/// (with its own cache), and the next one is only asked when a server doesn't answer.
#[derive(Clone)]
struct Nameservers {
    resolvers: Arc<[TokioResolver]>,
    rounds: usize,
}

impl Nameservers {
    fn new(config: ResolverConfig, mut options: ResolverOpts) -> io::Result<Self> {
        // resolv.conf's `attempts` is rounds over all servers, each server gets one try a round
        let rounds = options.attempts.max(1);
        options.attempts = 0;
        let (domain, search, name_servers) = config.into_parts();
        let resolvers = name_servers
            .into_iter()
            .map(|server| {
                TokioResolver::builder_with_config(
                    ResolverConfig::from_parts(domain.clone(), search.clone(), vec![server]),
                    TokioRuntimeProvider::default(),
                )
                .with_options(options.clone())
                .build()
                .map_err(io::Error::other)
            })
            .collect::<io::Result<_>>()?;
        Ok(Self { resolvers, rounds })
    }

    // ponytail: a dead primary costs its timeout on every lookup it can't answer from cache,
    // same as the system resolver. Remember the last server that answered if that shows up.
    async fn lookup(&self, name: &str) -> io::Result<Vec<IpAddr>> {
        let mut last_err = None;
        for _ in 0..self.rounds {
            for resolver in self.resolvers.iter() {
                match resolver.lookup_ip(name).await {
                    Ok(ips) => return Ok(ips.iter().collect()),
                    // "no such name" or "no records" is an answer, not a dead server
                    Err(err @ NetError::Dns(DnsError::NoRecordsFound(_))) => {
                        return Err(io::Error::other(err))
                    }
                    Err(err) => last_err = Some(err),
                }
            }
        }
        Err(match last_err {
            Some(err) => io::Error::other(err),
            None => io::Error::other("no nameservers configured"),
        })
    }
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
        let nameservers = nameservers();
        Box::pin(async move {
            let ips = nameservers?.lookup(name.as_str()).await?;
            Ok(with_connector_port(ips))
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

    use std::{net::Ipv4Addr, time::Duration};

    use hickory_resolver::{
        config::NameServerConfig,
        proto::{
            op::{Message, ResponseCode},
            rr::{rdata::A, RData, Record},
        },
    };
    use tokio::net::UdpSocket;

    const PRIMARY_IP: Ipv4Addr = Ipv4Addr::new(10, 1, 2, 3);
    const FALLBACK_IP: Ipv4Addr = Ipv4Addr::new(10, 9, 9, 9);
    const SLOW: Duration = Duration::from_millis(100);

    enum Reply {
        /// reads queries and never answers, like a nameserver that's down
        Never,
        Address(Ipv4Addr, Duration),
        /// the name exists, but has no address records
        NoRecords,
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
                        Reply::NoRecords => {}
                        Reply::NoSuchName => {
                            response.metadata.response_code = ResponseCode::NXDomain
                        }
                        Reply::Address(ip, delay) => {
                            tokio::time::sleep(delay).await;
                            if query.query_type() == RecordType::A {
                                response.add_answer(Record::from_rdata(
                                    query.name().clone(),
                                    60,
                                    RData::A(A(ip)),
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

    async fn resolve(primary: Reply, fallback: Reply) -> io::Result<Vec<IpAddr>> {
        let mut options = ResolverOpts::default();
        options.timeout = Duration::from_millis(300);
        options.attempts = 1;
        let name_servers = vec![nameserver(primary).await, nameserver(fallback).await];
        Nameservers::new(
            ResolverConfig::from_parts(None, vec![], name_servers),
            options,
        )?
        .lookup("products.internal.")
        .await
    }

    #[tokio::test]
    async fn fallback_answers_when_the_primary_is_down() {
        let ips = resolve(Reply::Never, Reply::Address(FALLBACK_IP, Duration::ZERO)).await;
        assert_eq!(ips.unwrap(), vec![IpAddr::V4(FALLBACK_IP)]);
    }

    #[tokio::test]
    async fn a_faster_fallback_never_beats_the_primary() {
        for fallback in [
            Reply::Address(FALLBACK_IP, Duration::ZERO),
            Reply::NoRecords,
            Reply::NoSuchName,
        ] {
            let ips = resolve(Reply::Address(PRIMARY_IP, SLOW), fallback).await;
            assert_eq!(ips.unwrap(), vec![IpAddr::V4(PRIMARY_IP)]);
        }
    }

    #[tokio::test]
    async fn the_primary_saying_no_such_name_is_final() {
        let ips = resolve(
            Reply::NoSuchName,
            Reply::Address(FALLBACK_IP, Duration::ZERO),
        )
        .await;
        assert!(ips.is_err());
    }
}
