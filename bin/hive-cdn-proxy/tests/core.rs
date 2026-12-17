//! Single cases for the core, driven by hand. The simulation covers the mix.

use std::time::Duration;

use bytes::Bytes;
use hive_cdn_proxy::core::{
    Action, CdnKey, Config, ETag, Input, Key, Persistence, Proxy, Record, Reply, ReqId, Time,
    Upstream,
};

const PATH: &str = "/artifacts/v1/t/supergraph";

/// Version `v`, published at second `at`.
fn version(v: u32, at: u64) -> Record {
    Record {
        etag: ETag::new(format!("\"v{v}\"")),
        body: Bytes::from(format!("sdl v{v}")),
        published: Some(Time::from_millis(at * 1_000)),
    }
}

struct Test {
    proxy: Proxy,
    now: Time,
    next_id: u64,
}

impl Test {
    fn new() -> Test {
        Test::with(Config::default())
    }

    fn with(cfg: Config) -> Test {
        let cfg = Config {
            fresh: Duration::from_secs(1),
            ..cfg
        };
        Test {
            proxy: Proxy::new(cfg, Persistence::MemoryOnly),
            now: Time::from_millis(1_000_000),
            next_id: 0,
        }
    }

    /// A router poll whose CDN calls all get `cdn`, after the copy has gone stale.
    fn poll(&mut self, holding: Option<&Record>, cdn: Upstream) -> Reply {
        self.now = self.now + Duration::from_secs(2);
        self.next_id += 1;
        let id = ReqId(self.next_id);
        let request = Input::Request {
            id,
            path: PATH.into(),
            cdn_key: CdnKey::new("key"),
            if_none_match: holding.map(|r| r.etag.clone()),
        };
        let mut pending = vec![request, Input::Tick];
        let mut reply = None;
        while let Some(input) = pending.pop() {
            for action in self.proxy.handle(self.now, input) {
                match action {
                    Action::Reply { id: got, reply: r } if got == id => reply = Some(r),
                    Action::Fetch { key, fetch, .. } => pending.push(Input::Upstream {
                        key,
                        fetch,
                        result: cdn.clone(),
                    }),
                    _ => {}
                }
            }
        }
        reply.expect("every poll gets a reply")
    }

    fn cached(&self) -> Option<&ETag> {
        self.proxy.cached_etag(&Key::new(PATH, &CdnKey::new("key")))
    }
}

#[test]
fn a_rollback_reaches_routers() {
    let mut t = Test::new();
    let (v1, v2) = (version(1, 10), version(2, 20));
    assert_eq!(
        t.poll(None, Upstream::Ok(v1.clone())),
        Reply::Ok(v1.clone())
    );
    assert_eq!(
        t.poll(Some(&v1), Upstream::Ok(v2.clone())),
        Reply::Ok(v2.clone())
    );

    // the same schema as v1 published again, later than v2: routers move to it
    let again = version(1, 30);
    assert_eq!(
        t.poll(Some(&v2), Upstream::Ok(again.clone())),
        Reply::Ok(again)
    );
    assert_eq!(t.cached(), Some(&v1.etag));
}

#[test]
fn a_lagging_edge_is_ignored() {
    let mut t = Test::new();
    let (v1, v2) = (version(1, 10), version(2, 20));
    t.poll(None, Upstream::Ok(v1.clone()));
    t.poll(Some(&v1), Upstream::Ok(v2.clone()));

    // an edge still on v1, with v1's date: nobody goes back
    assert_eq!(t.poll(Some(&v2), Upstream::Ok(v1)), Reply::NotModified);
    assert_eq!(t.cached(), Some(&v2.etag));
}

#[test]
fn a_lagging_edge_is_ignored_after_history_forgot_it() {
    let mut t = Test::with(Config {
        history: 1,
        ..Config::default()
    });
    let (v1, v2, v3) = (version(1, 10), version(2, 20), version(3, 30));
    t.poll(None, Upstream::Ok(v1.clone()));
    t.poll(Some(&v1), Upstream::Ok(v2.clone()));
    t.poll(Some(&v2), Upstream::Ok(v3.clone()));

    // v1 is out of history, but its date still says it's older
    assert_eq!(t.poll(Some(&v3), Upstream::Ok(v1)), Reply::NotModified);
    assert_eq!(t.cached(), Some(&v3.etag));
}
