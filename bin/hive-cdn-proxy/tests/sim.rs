//! Deterministic simulation of router pods <-> proxy replicas <-> CDN (<-> store).
//!
//! Every run is driven by one seed: the CDN goes down and comes back, answers
//! 5xx or never answers, publishes new versions and revokes a key; replicas
//! restart and lose their memory; the store fails reads and writes; router pods
//! restart, reconnect to other replicas and fall back to the CDN. Each run ends
//! with a calm phase where nothing fails.
//!
//! Checked on every step:
//! - no rollback: a router never gets a version older than the one it holds
//! - isolation: a body only ever reaches a router whose key may read it
//! - revocation: a replica that got a 401 for a key never serves it a body again,
//!   and once the CDN has been reliable for a while it serves a revoked key nothing
//! - backoff: after a failed CDN request, the next one for that key waits
//! - availability: a router with no copy gets a body, before its own timeout, when
//!   the replica it asked, or the store, has one
//! - bounded lag: while the CDN works, whichever replica a router asks leaves it at
//!   most `fresh` plus one CDN round trip behind the latest publish
//! - dedup: one CDN request per key per replica at a time
//! - no sweep during an outage
//! - every request to a live replica is answered exactly once
//!
//! Checked at the end: after the calm phase every router runs the latest version.
//!
//! `SIM_SEEDS=n` runs n seeds (default 300), `SIM_SEED=s` runs one seed with a trace.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::time::Duration;

use bytes::Bytes;
use hive_cdn_proxy::core::{
    Action, CdnKey, Config, Cred, ETag, FetchId, Input, Key, Persistence, Proxy, Record, Reply,
    ReqId, Time, Upstream,
};

/// The simulation's clock: milliseconds from the start of the run.
type Millis = u64;

fn ms(d: Duration) -> Millis {
    d.as_millis() as Millis
}

/// Set by the first failing seed, so the other threads stop instead of running on.
static FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // splitmix64: tiny, and the same sequence forever, so a seed stays a repro
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo + 1)
    }
    fn chance(&mut self, p: f64) -> bool {
        (self.next() as f64 / u64::MAX as f64) < p
    }
    fn millis(&mut self, lo: u64, hi: u64) -> Duration {
        Duration::from_millis(self.range(lo, hi))
    }
    fn pick(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[derive(Clone, Debug)]
enum Origin {
    Replica {
        rep: usize,
        gen: u64,
        key: Key,
        fetch: FetchId,
    },
    Router {
        r: usize,
        req: u64,
    },
}

#[derive(Clone, Debug)]
enum StoreOp {
    Load(Key),
    Put(Key, Record),
    Touch(Key),
    Delete(Key),
    DeleteCred(Cred),
    Sweep(Time),
}

#[derive(Clone, Debug)]
enum Ev {
    RouterPoll(usize),
    ToReplica {
        rep: usize,
        gen: u64,
        input: Input,
    },
    ProxyReply {
        r: usize,
        req: u64,
        reply: Reply,
    },
    CdnReply {
        r: usize,
        req: u64,
        result: Upstream,
    },
    RouterTimeout {
        r: usize,
        req: u64,
    },
    CdnArrive {
        origin: Origin,
        path: String,
        cdn_key: CdnKey,
        etag: Option<ETag>,
    },
    StoreArrive {
        rep: usize,
        gen: u64,
        op: StoreOp,
    },
    Tick(usize),
    Publish(usize),
    CdnUp(bool),
    Restart(usize),
    Revoke(usize),
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Proxy,
    Cdn,
}

struct Router {
    target: usize,
    cdn_key: CdnKey,
    /// (etag, version) of the supergraph it runs.
    held: Option<(ETag, u32)>,
    replica: Option<usize>,
    pending: Option<(u64, Stage)>,
}

struct Params {
    replicas: usize,
    routers: usize,
    targets: usize,
    persistence: Persistence,
    store_fail: f64,
    cdn_fail: f64,
    cdn_lost: f64,
    /// Share of CDN answers that take almost the whole upstream timeout.
    cdn_slow: f64,
    /// Average gap between publishes.
    publish_every: Millis,
    /// Router poll interval range.
    poll: (Millis, Millis),
    /// Chance per poll that the router pod is replaced by a new one with nothing.
    pod_restart: f64,
    /// Worst case for consistency: every poll goes to a different replica.
    hop_every_poll: bool,
    lat_max: Millis,
    upstream_timeout: Millis,
    router_timeout: Millis,
    duration: Millis,
    calm: Millis,
    cfg: Config,
}

struct World {
    seed: u64,
    rng: Rng,
    p: Params,
    now: Millis,
    seq: u64,
    queue: BinaryHeap<Reverse<(Millis, u64)>>,
    events: HashMap<u64, Ev>,
    trace: VecDeque<String>,
    verbose: bool,

    cdn_up: bool,
    cdn_last_up: Millis,
    /// Latest version per target. Version v has ETag "t{t}-v{v}".
    latest: Vec<u32>,
    /// When each version went live: published[t][v - 1].
    published: Vec<Vec<Millis>>,
    /// Last moment the CDN was down.
    cdn_down_last: Option<Millis>,
    req_sent: HashMap<u64, Millis>,
    /// Requests with no copy sent to a replica that had one: they must get a body.
    must_answer: HashMap<u64, usize>,
    /// Revocation time of each target's spare key.
    revoked_at: Vec<Option<Millis>>,

    /// Each record with when it was last written or marked as read.
    store: HashMap<Key, (Record, Millis)>,
    /// When each key last left the store, so availability isn't blamed on a delete.
    store_deleted_at: HashMap<Key, Millis>,
    /// Since when each key has been in the store without a break.
    store_since: HashMap<Key, Millis>,
    req_arrived: HashMap<u64, Millis>,

    cores: Vec<Proxy>,
    gens: Vec<u64>,
    in_fetch: HashSet<(usize, u64, Key)>,
    /// When a replica's last CDN request for a key failed, until something else comes back.
    failed_at: HashMap<(usize, u64, Key), Millis>,
    /// Credentials each replica process got a 401 for.
    saw_401: HashSet<(usize, u64, Cred)>,
    req_keys: HashMap<u64, (Key, CdnKey)>,

    routers: Vec<Router>,
    next_req: u64,
    /// Requests delivered to a replica: (rep, gen) -> unanswered request ids.
    open: HashMap<(usize, u64), HashMap<u64, Millis>>,
    answered: HashSet<u64>,
}

fn target_path(t: usize) -> String {
    format!("/artifacts/v1/t{t}/supergraph")
}

fn parse_body(body: &Bytes) -> (usize, u32) {
    let s = std::str::from_utf8(body).unwrap();
    let (t, v) = s.trim_start_matches('t').split_once("-v").unwrap();
    (t.parse().unwrap(), v.parse().unwrap())
}

impl World {
    fn new(seed: u64, verbose: bool) -> World {
        let mut rng = Rng(seed);
        let cfg = Config {
            fresh: rng.millis(1_000, 10_000),
            idle: rng.millis(20_000, 300_000),
            history: rng.range(1, 4) as usize,
            max_bytes: if rng.chance(0.3) { 20 } else { 1 << 20 },
            store_touch_every: rng.millis(5_000, 60_000),
            store_idle: rng.millis(60_000, 600_000),
            sweep_every: rng.millis(5_000, 60_000),
            sweep_only_if_cdn_answered_within: rng.millis(5_000, 60_000),
            retry_min: Duration::from_secs(1),
            retry_max: rng.millis(2_000, 30_000),
        };
        let lat_max = rng.range(1, 300);
        let upstream_timeout = [1_000, 5_000, 15_000][rng.pick(3)];
        let mut p = Params {
            replicas: rng.range(1, 3) as usize,
            hop_every_poll: false,
            routers: rng.range(2, 10) as usize,
            targets: rng.range(1, 3) as usize,
            persistence: if rng.chance(0.6) {
                Persistence::Store
            } else {
                Persistence::MemoryOnly
            },
            store_fail: if rng.chance(0.5) { 0.0 } else { 0.2 },
            cdn_fail: [0.0, 0.1, 0.4][rng.pick(3)],
            cdn_lost: [0.0, 0.05][rng.pick(2)],
            cdn_slow: [0.0, 0.1, 0.3][rng.pick(3)],
            publish_every: [2_000, 20_000, 120_000][rng.pick(3)],
            poll: [(5_000, 10_000), (500, 2_000)][rng.pick(2)],
            pod_restart: [0.02, 0.2][rng.pick(2)],
            lat_max,
            upstream_timeout,
            router_timeout: 2 * upstream_timeout + 4 * lat_max,
            duration: 30 * 60_000,
            calm: 3 * 60_000,
            cfg,
        };
        if rng.chance(0.3) {
            p.replicas = 2;
            p.hop_every_poll = true;
        }
        let mut w = World {
            seed,
            rng,
            now: 0,
            seq: 0,
            queue: BinaryHeap::new(),
            events: HashMap::new(),
            trace: VecDeque::new(),
            verbose,
            cdn_up: true,
            cdn_last_up: 0,
            latest: vec![1; p.targets],
            published: vec![vec![0]; p.targets],
            cdn_down_last: None,
            req_sent: HashMap::new(),
            must_answer: HashMap::new(),
            revoked_at: vec![None; p.targets],
            store: HashMap::new(),
            store_deleted_at: HashMap::new(),
            store_since: HashMap::new(),
            req_arrived: HashMap::new(),
            cores: (0..p.replicas)
                .map(|_| Proxy::new(p.cfg.clone(), p.persistence))
                .collect(),
            gens: vec![0; p.replicas],
            in_fetch: HashSet::new(),
            failed_at: HashMap::new(),
            saw_401: HashSet::new(),
            req_keys: HashMap::new(),
            routers: Vec::new(),
            next_req: 1,
            open: HashMap::new(),
            answered: HashSet::new(),
            p,
        };
        for r in 0..w.p.routers {
            let target = w.rng.pick(w.p.targets);
            // a few routers use the spare key, which gets revoked; one in a while uses a bogus key
            let cdn_key = match w.rng.range(0, 9) {
                0 => format!("bogus-{r}"),
                1 | 2 => format!("spare-t{target}"),
                _ => format!("main-t{target}"),
            };
            let cdn_key = CdnKey::new(cdn_key);
            w.routers.push(Router {
                target,
                cdn_key,
                held: None,
                replica: None,
                pending: None,
            });
            let at = w.rng.range(0, 20_000);
            w.at(at, Ev::RouterPoll(r));
        }
        for rep in 0..w.p.replicas {
            w.at(1_000, Ev::Tick(rep));
        }
        for t in 0..w.p.targets {
            let at = w.rng.range(60_000, w.p.duration - w.p.calm);
            w.at(at, Ev::Revoke(t));
        }
        // chaos, scheduled up front, all before the calm phase
        let chaos_end = w.p.duration - w.p.calm;
        let mut t = 0;
        loop {
            t += w.rng.range(5_000, 120_000);
            if t >= chaos_end {
                break;
            }
            let ev = match w.rng.range(4, 9) {
                4..=5 => Ev::CdnUp(false),
                6 => Ev::CdnUp(true),
                _ => Ev::Restart(w.rng.pick(w.p.replicas)),
            };
            w.at(t, ev);
        }
        w.at(chaos_end, Ev::CdnUp(true));
        let mut t = 0;
        loop {
            t += w.rng.range(1, 2 * w.p.publish_every);
            if t >= chaos_end {
                break;
            }
            let target = w.rng.pick(w.p.targets);
            w.at(t, Ev::Publish(target));
        }
        w
    }

    fn calm(&self) -> bool {
        self.now >= self.p.duration - self.p.calm
    }

    fn at(&mut self, at: Millis, ev: Ev) {
        self.seq += 1;
        self.events.insert(self.seq, ev);
        self.queue.push(Reverse((at, self.seq)));
    }

    fn after(&mut self, delay: Millis, ev: Ev) {
        self.at(self.now + delay, ev);
    }

    fn lat(&mut self) -> Millis {
        self.rng.range(0, self.p.lat_max)
    }

    fn log(&mut self, line: String) {
        if self.verbose {
            println!("{:>8} {line}", self.now);
        }
        self.trace.push_back(format!("{:>8} {line}", self.now));
        if self.trace.len() > 80 {
            self.trace.pop_front();
        }
    }

    fn fail(&self, msg: String) -> ! {
        FAILED.store(true, std::sync::atomic::Ordering::Relaxed);
        let trace: Vec<&String> = self.trace.iter().collect();
        panic!(
            "seed {} at {}ms: {msg}\nrerun with SIM_SEED={} for the full trace\nlast events:\n{}",
            self.seed,
            self.now,
            self.seed,
            trace
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    fn run(&mut self) {
        while let Some(Reverse((at, id))) = self.queue.pop() {
            if at > self.p.duration {
                break;
            }
            self.now = at;
            if self.cdn_up {
                self.cdn_last_up = at;
            } else {
                self.cdn_down_last = Some(at);
            }
            let ev = self.events.remove(&id).unwrap();
            self.step(ev);
        }
        self.check_end();
    }

    fn step(&mut self, ev: Ev) {
        match ev {
            Ev::RouterPoll(r) => self.router_poll(r),
            Ev::ToReplica { rep, gen, input } => self.deliver(rep, gen, input),
            Ev::ProxyReply { r, req, reply } => self.proxy_reply(r, req, reply),
            Ev::CdnReply { r, req, result } => self.cdn_reply(r, req, result),
            Ev::RouterTimeout { r, req } => {
                if self.routers[r].pending == Some((req, Stage::Proxy)) {
                    self.check_answered(req, "timed out");
                    self.log(format!(
                        "router {r} req {req}: proxy timed out, trying the CDN"
                    ));
                    self.routers[r].replica = None;
                    self.router_to_cdn(r, req);
                } else if self.routers[r].pending == Some((req, Stage::Cdn)) {
                    self.routers[r].pending = None;
                }
            }
            Ev::CdnArrive {
                origin,
                path,
                cdn_key,
                etag,
            } => self.cdn_arrive(origin, path, cdn_key, etag),
            Ev::StoreArrive { rep, gen, op } => self.store_arrive(rep, gen, op),
            Ev::Tick(rep) => {
                let gen = self.gens[rep];
                self.feed(rep, gen, Input::Tick);
                self.after(1_000, Ev::Tick(rep));
            }
            Ev::Publish(t) => {
                self.latest[t] += 1;
                self.published[t].push(self.now);
                self.log(format!("publish t{t} v{}", self.latest[t]));
            }
            Ev::CdnUp(up) => {
                self.cdn_up = up;
                self.log(format!("cdn up={up}"));
            }
            Ev::Restart(rep) => {
                self.gens[rep] += 1;
                self.cores[rep] = Proxy::new(self.p.cfg.clone(), self.p.persistence);
                self.in_fetch.retain(|(r, _, _)| *r != rep);
                self.log(format!("replica {rep} restarted"));
            }
            Ev::Revoke(t) => {
                self.revoked_at[t] = Some(self.now);
                self.log(format!("spare key of t{t} revoked"));
            }
        }
    }

    fn router_poll(&mut self, r: usize) {
        let next = self.rng.range(self.p.poll.0, self.p.poll.1);
        self.after(next, Ev::RouterPoll(r));
        if self.routers[r].pending.is_some() {
            return;
        }
        // a pod restart: the new pod starts with nothing
        if !self.calm() && self.rng.chance(self.p.pod_restart) {
            self.routers[r].held = None;
            self.routers[r].replica = None;
        }
        if self.p.hop_every_poll {
            let next = self.routers[r].replica.map_or(0, |rep| rep + 1);
            self.routers[r].replica = Some(next % self.p.replicas);
        } else if self.routers[r].replica.is_none() || self.rng.chance(0.2) {
            self.routers[r].replica = Some(self.rng.pick(self.p.replicas));
        }
        let req = self.next_req;
        self.next_req += 1;
        self.req_sent.insert(req, self.now);
        let rep = self.routers[r].replica.unwrap();
        let gen = self.gens[rep];
        self.routers[r].pending = Some((req, Stage::Proxy));
        let input = Input::Request {
            id: ReqId(req),
            path: target_path(self.routers[r].target),
            cdn_key: self.routers[r].cdn_key.clone(),
            if_none_match: self.routers[r].held.as_ref().map(|h| h.0.clone()),
        };
        let lat = self.lat();
        self.after(lat, Ev::ToReplica { rep, gen, input });
        let timeout = self.p.router_timeout;
        self.after(timeout, Ev::RouterTimeout { r, req });
    }

    fn deliver(&mut self, rep: usize, gen: u64, input: Input) {
        if gen != self.gens[rep] {
            return; // that process is gone
        }
        if let Input::Upstream { key, result, .. } = &input {
            let key = key.clone();
            self.in_fetch.remove(&(rep, gen, key.clone()));
            match result {
                Upstream::Failed => {
                    self.failed_at.insert((rep, gen, key), self.now);
                }
                Upstream::Unauthorized => {
                    self.saw_401.insert((rep, gen, key.cred.clone()));
                    self.failed_at.remove(&(rep, gen, key));
                }
                _ => {
                    self.failed_at.remove(&(rep, gen, key));
                }
            }
        }
        self.feed(rep, gen, input);
    }

    fn feed(&mut self, rep: usize, gen: u64, input: Input) {
        // what the availability check needs to know before the core runs
        let mut immediate: Option<(u64, bool)> = None;
        if let Input::Request {
            id,
            path,
            cdn_key,
            if_none_match,
        } = &input
        {
            let id = &id.0;
            let key = Key::new(path, cdn_key);
            self.req_keys.insert(*id, (key.clone(), cdn_key.clone()));
            self.req_arrived.insert(*id, self.now);
            let has = self.cores[rep].cached_etag(&key).is_some();
            if if_none_match.is_none() {
                immediate = Some((*id, has));
            }
            self.open
                .entry((rep, gen))
                .or_default()
                .insert(*id, self.now);
            self.log(format!(
                "replica {rep} <- req {id} {path} inm={if_none_match:?} has={has}"
            ));
        }
        let actions = self.cores[rep].handle(Time::from_millis(self.now), input);
        if let Some((id, true)) = immediate {
            self.must_answer.insert(id, rep);
        }
        for action in actions {
            self.act(rep, gen, action);
        }
    }

    fn act(&mut self, rep: usize, gen: u64, action: Action) {
        match action {
            Action::Reply { id, reply } => {
                let id = id.0;
                if self
                    .open
                    .entry((rep, gen))
                    .or_default()
                    .remove(&id)
                    .is_none()
                    || !self.answered.insert(id)
                {
                    self.fail(format!(
                        "replica {rep} answered req {id} twice, or a request it never got"
                    ));
                }
                if matches!(reply, Reply::Ok(_)) {
                    let (key, cdn_key) = self.req_keys[&id].clone();
                    if self.saw_401.contains(&(rep, gen, key.cred.clone())) {
                        self.fail(format!(
                            "replica {rep} served a body to a key the CDN had rejected"
                        ));
                    }
                    // Once the CDN has been reliable for longer than a fresh copy lasts
                    // (plus a backoff and a CDN round trip), every copy was checked with the
                    // CDN since the revocation, so a revoked key gets nothing.
                    let revoked = (0..self.p.targets).any(|t| {
                        self.revoked_at[t].is_some() && cdn_key.as_str() == format!("spare-t{t}")
                    });
                    let reliable_since = self.p.duration - self.p.calm
                        + ms(self.p.cfg.fresh)
                        + ms(self.p.cfg.retry_max)
                        + self.p.router_timeout;
                    if revoked && self.now > reliable_since {
                        self.fail(format!(
                            "replica {rep} served a revoked key after the CDN was back"
                        ));
                    }
                }
                let r = self
                    .routers
                    .iter()
                    .position(|ro| ro.pending.is_some_and(|p| p.0 == id));
                self.log(format!("replica {rep} -> req {id}: {}", short(&reply)));
                if let Some(r) = r {
                    let lat = self.lat();
                    self.after(lat, Ev::ProxyReply { r, req: id, reply });
                }
            }
            Action::Fetch {
                key,
                fetch,
                cdn_key,
                etag,
            } => {
                let path = key.path.clone();
                if let Some(at) = self.failed_at.get(&(rep, gen, key.clone())) {
                    if self.now < at + ms(self.p.cfg.retry_min) {
                        self.fail(format!(
                            "replica {rep} retried {path} {}ms after a failure",
                            self.now - at
                        ));
                    }
                }
                if !self.in_fetch.insert((rep, gen, key.clone())) {
                    self.fail(format!(
                        "replica {rep} sent a second CDN request for {path} while one was out"
                    ));
                }
                self.log(format!(
                    "replica {rep} fetch {fetch:?} {path} etag={etag:?}"
                ));
                let origin = Origin::Replica {
                    rep,
                    gen,
                    key: key.clone(),
                    fetch,
                };
                if !self.calm() && self.rng.chance(self.p.cdn_lost) {
                    let timeout = self.p.upstream_timeout;
                    self.after(
                        timeout,
                        Ev::ToReplica {
                            rep,
                            gen,
                            input: Input::Upstream {
                                key,
                                fetch,
                                result: Upstream::Failed,
                            },
                        },
                    );
                    return;
                }
                let lat = self.lat();
                self.after(
                    lat,
                    Ev::CdnArrive {
                        origin,
                        path,
                        cdn_key,
                        etag,
                    },
                );
            }
            Action::StoreLoad { key } => self.store_op(rep, gen, StoreOp::Load(key)),
            Action::StorePut { key, record } => self.store_op(rep, gen, StoreOp::Put(key, record)),
            Action::StoreTouch { key } => self.store_op(rep, gen, StoreOp::Touch(key)),
            Action::StoreDelete { key } => self.store_op(rep, gen, StoreOp::Delete(key)),
            Action::StoreDeleteCred { cred } => self.store_op(rep, gen, StoreOp::DeleteCred(cred)),
            Action::StoreSweep { unused_before } => {
                // the core counts from when the CDN's answer arrived, which can be up to a
                // slow answer later than when the CDN sent it
                let window = ms(self.p.cfg.sweep_only_if_cdn_answered_within)
                    + self.p.upstream_timeout
                    + self.p.lat_max;
                if self.now.saturating_sub(self.cdn_last_up) >= window {
                    self.fail(format!(
                        "replica {rep} swept the store while the CDN was down"
                    ));
                }
                self.store_op(rep, gen, StoreOp::Sweep(unused_before));
            }
        }
    }

    fn store_op(&mut self, rep: usize, gen: u64, op: StoreOp) {
        let lat = self.lat();
        self.after(lat, Ev::StoreArrive { rep, gen, op });
    }

    fn store_arrive(&mut self, rep: usize, gen: u64, op: StoreOp) {
        let failed = !self.calm() && self.rng.chance(self.p.store_fail);
        match op {
            StoreOp::Load(key) => {
                let record = if failed {
                    None
                } else {
                    self.store.get(&key).map(|(record, _)| record.clone())
                };
                let lat = self.lat();
                self.after(
                    lat,
                    Ev::ToReplica {
                        rep,
                        gen,
                        input: Input::StoreLoaded { key, record },
                    },
                );
            }
            _ if failed => {}
            StoreOp::Put(key, record) => {
                self.store_since.entry(key.clone()).or_insert(self.now);
                // the same rule the real store applies: never replace a newer version
                let entry = self.store.entry(key).or_insert((record.clone(), self.now));
                if record.may_replace(&entry.0) {
                    entry.0 = record;
                }
                entry.1 = self.now;
            }
            // like the store's own modified time: the latest mark wins, whatever order
            StoreOp::Touch(key) => {
                if let Some((_, used)) = self.store.get_mut(&key) {
                    *used = self.now;
                }
            }
            StoreOp::Delete(key) => {
                self.store.remove(&key);
                self.store_since.remove(&key);
                self.store_deleted_at.insert(key, self.now);
            }
            StoreOp::DeleteCred(cred) => {
                let gone: Vec<Key> = self
                    .store
                    .keys()
                    .filter(|k| k.cred == cred)
                    .cloned()
                    .collect();
                for key in gone {
                    self.store.remove(&key);
                    self.store_since.remove(&key);
                    self.store_deleted_at.insert(key, self.now);
                }
            }
            StoreOp::Sweep(before) => {
                let gone: Vec<Key> = self
                    .store
                    .iter()
                    .filter(|(_, (_, used))| *used < before.as_millis())
                    .map(|(k, _)| k.clone())
                    .collect();
                for key in gone {
                    self.store.remove(&key);
                    self.store_since.remove(&key);
                    self.store_deleted_at.insert(key, self.now);
                }
            }
        }
    }

    fn authorized(&self, cdn_key: &CdnKey, path: &str) -> Option<usize> {
        let cdn_key = cdn_key.as_str();
        let t: usize = path
            .trim_start_matches("/artifacts/v1/t")
            .split('/')
            .next()?
            .parse()
            .ok()?;
        if cdn_key == format!("main-t{t}") {
            return Some(t);
        }
        if cdn_key == format!("spare-t{t}") && self.revoked_at[t].is_none() {
            return Some(t);
        }
        None
    }

    fn cdn_arrive(&mut self, origin: Origin, path: String, cdn_key: CdnKey, etag: Option<ETag>) {
        let result = if !self.cdn_up || (!self.calm() && self.rng.chance(self.p.cdn_fail)) {
            Upstream::Failed
        } else {
            match self.authorized(&cdn_key, &path) {
                None => Upstream::Unauthorized,
                Some(t) => {
                    let current = format!("t{t}-v{}", self.latest[t]);
                    if etag.as_ref().map(ETag::as_str) == Some(current.as_str()) {
                        Upstream::NotModified
                    } else {
                        // like the real CDN: the publish time, to the second
                        let published = self.published[t][self.latest[t] as usize - 1];
                        Upstream::Ok(Record {
                            body: Bytes::from(current.clone()),
                            etag: ETag::new(current),
                            published: Some(Time::from_millis(published / 1_000 * 1_000)),
                        })
                    }
                }
            }
        };
        let mut lat = self.lat();
        if !self.calm() && self.rng.chance(self.p.cdn_slow) {
            lat += self.rng.range(0, self.p.upstream_timeout - self.p.lat_max);
        }
        match origin {
            Origin::Replica {
                rep,
                gen,
                key,
                fetch,
            } => self.after(
                lat,
                Ev::ToReplica {
                    rep,
                    gen,
                    input: Input::Upstream { key, fetch, result },
                },
            ),
            Origin::Router { r, req } => self.after(lat, Ev::CdnReply { r, req, result }),
        }
    }

    fn router_to_cdn(&mut self, r: usize, req: u64) {
        self.routers[r].pending = Some((req, Stage::Cdn));
        let path = target_path(self.routers[r].target);
        let cdn_key = self.routers[r].cdn_key.clone();
        let etag = self.routers[r].held.as_ref().map(|h| h.0.clone());
        let lat = self.lat();
        self.after(
            lat,
            Ev::CdnArrive {
                origin: Origin::Router { r, req },
                path,
                cdn_key,
                etag,
            },
        );
    }

    fn accept(&mut self, r: usize, from: &str, etag: ETag, body: Bytes) {
        let (t, v) = parse_body(&body);
        let router = &self.routers[r];
        if t != router.target {
            self.fail(format!(
                "router {r} (t{}) got t{t}'s supergraph from {from}",
                router.target
            ));
        }
        if router.cdn_key.as_str().starts_with("bogus") {
            self.fail(format!(
                "router {r} with a bogus key got a body from {from}"
            ));
        }
        if let Some((_, held)) = &router.held {
            if v < *held {
                self.fail(format!(
                    "router {r} rolled back from v{held} to v{v} via {from}"
                ));
            }
        }
        self.log(format!("router {r} runs t{t} v{v} (from {from})"));
        self.routers[r].held = Some((etag, v));
    }

    fn proxy_reply(&mut self, r: usize, req: u64, reply: Reply) {
        if self.routers[r].pending != Some((req, Stage::Proxy)) {
            return; // it already timed out and moved on
        }
        match reply {
            Reply::Ok(version) => {
                self.accept(r, "proxy", version.etag, version.body);
                self.routers[r].pending = None;
                self.check_lag(r, req);
            }
            Reply::NotModified => {
                if self.routers[r].held.is_none() {
                    self.fail(format!("router {r} got 304 without holding anything"));
                }
                self.routers[r].pending = None;
                self.check_lag(r, req);
            }
            Reply::NotFound | Reply::Unauthorized | Reply::Unavailable => {
                if matches!(reply, Reply::Unavailable) {
                    self.check_answered(req, "got 'unavailable'");
                }
                if matches!(reply, Reply::Unavailable) && self.routers[r].held.is_none() {
                    self.check_unavailable(r, req);
                }
                self.routers[r].replica = None;
                self.router_to_cdn(r, req);
            }
        }
    }

    /// While the CDN works, no replica may leave a router more than `fresh` plus one
    /// CDN round trip behind, whichever replica it asked. So replicas can disagree
    /// only within that window, and only during a publish.
    fn check_lag(&mut self, r: usize, req: u64) {
        let reliable_cdn = self.p.cdn_fail == 0.0 && self.p.cdn_lost == 0.0;
        if !reliable_cdn || !self.routers[r].cdn_key.as_str().starts_with("main") {
            return;
        }
        let bound = ms(self.p.cfg.fresh) + self.p.upstream_timeout;
        let Some(since) = self.req_sent[&req].checked_sub(bound) else {
            return;
        };
        // after an outage a replica in backoff notices the CDN is back only on its next try
        if self
            .cdn_down_last
            .is_some_and(|down| down + ms(self.p.cfg.retry_max) >= since)
        {
            return; // an outage in the window: only "never backwards" holds then
        }
        let t = self.routers[r].target;
        let due = self.published[t].iter().filter(|at| **at <= since).count() as u32;
        let have = self.routers[r].held.as_ref().map_or(0, |h| h.1);
        if have < due {
            self.fail(format!(
                "router {r} left on t{t} v{have} by replica {:?} (req {req} sent {}, cdn down last {:?}); v{due} went live {}ms before it asked",
                self.routers[r].replica,
                self.req_sent[&req],
                self.cdn_down_last,
                self.req_sent[&req] - self.published[t][due as usize - 1]
            ));
        }
    }

    /// A router with no copy asked a replica that had one: it must get a body,
    /// unless that replica restarted and lost the request.
    fn check_answered(&mut self, req: u64, what: &str) {
        let Some(rep) = self.must_answer.get(&req).copied() else {
            return;
        };
        let live = self
            .open
            .get(&(rep, self.gens[rep]))
            .is_some_and(|open| open.contains_key(&req));
        let answered_unavailable = what != "timed out";
        if live || answered_unavailable {
            self.fail(format!(
                "req {req} with no copy {what}, though replica {rep} had a copy"
            ));
        }
    }

    /// A router with nothing got "unavailable": only fine if no copy was around.
    fn check_unavailable(&mut self, r: usize, req: u64) {
        let key = Key::new(
            &target_path(self.routers[r].target),
            &self.routers[r].cdn_key,
        );
        let store_reliable = self.p.store_fail == 0.0;
        let arrived = self.req_arrived[&req];
        // in the store before the request arrived, and never left since
        let held = self
            .store_since
            .get(&key)
            .is_some_and(|since| *since < arrived);
        if self.p.persistence == Persistence::Store && store_reliable && held {
            self.fail(format!(
                "router {r} got 'unavailable' while the store held a copy"
            ));
        }
    }

    fn cdn_reply(&mut self, r: usize, req: u64, result: Upstream) {
        if self.routers[r].pending != Some((req, Stage::Cdn)) {
            return;
        }
        self.routers[r].pending = None;
        if let Upstream::Ok(version) = result {
            self.accept(r, "cdn", version.etag, version.body);
        }
    }

    fn check_end(&mut self) {
        for (r, router) in self.routers.iter().enumerate() {
            if !router.cdn_key.as_str().starts_with("main") {
                continue;
            }
            let want = self.latest[router.target];
            let have = router.held.as_ref().map(|h| h.1);
            if have != Some(want) {
                self.fail(format!(
                    "after the calm phase router {r} runs {have:?}, latest is v{want}"
                ));
            }
        }
        // anything that arrived within one router timeout of the end may still be in flight
        let cutoff = self.p.duration - self.p.router_timeout;
        for ((rep, gen), ids) in &self.open {
            let stuck: Vec<&u64> = ids
                .iter()
                .filter(|(_, at)| **at < cutoff)
                .map(|(id, _)| id)
                .collect();
            if *gen == self.gens[*rep] && !stuck.is_empty() {
                self.fail(format!("replica {rep} never answered requests {stuck:?}"));
            }
        }
    }
}

fn short(reply: &Reply) -> String {
    match reply {
        Reply::Ok(version) => format!("200 {}", version.etag.as_str()),
        Reply::NotModified => "304".into(),
        Reply::NotFound => "404".into(),
        Reply::Unauthorized => "401".into(),
        Reply::Unavailable => "unavailable".into(),
    }
}

#[test]
fn simulation() {
    if let Ok(seed) = std::env::var("SIM_SEED") {
        World::new(seed.parse().unwrap(), true).run();
        return;
    }
    let seeds: u64 = std::env::var("SIM_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let next = std::sync::atomic::AtomicU64::new(0);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    // each seed is its own world, so seeds run on all cores; a panic in any of them fails the test
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let seed = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if seed >= seeds || FAILED.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                World::new(seed, false).run();
            });
        }
    });
}
