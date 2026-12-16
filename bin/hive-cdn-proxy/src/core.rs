//! The proxy's decisions, with no I/O and no clock of its own.
//!
//! The HTTP shell (and the simulation in `tests/`) feeds it inputs with the
//! current time and carries out the actions it hands back. Keeping it pure is
//! what lets the simulation replay thousands of seeded runs deterministically.
//!
//! Scope for now: supergraph-like artifacts, which change over time and are
//! revalidated by ETag. Persisted documents come later.

use std::collections::{HashMap, VecDeque};

use bytes::Bytes;
use sha2::{Digest, Sha256};

pub type Millis = u64;
pub type ReqId = u64;
pub type FetchId = u64;

#[derive(Clone, Debug)]
pub struct Config {
    /// After this long the copy is revalidated with the CDN on the next read. Also
    /// the most replicas can disagree while the CDN works: lower means replicas
    /// pick up a publish sooner, at one CDN request per key per replica per window.
    pub fresh: Millis,
    /// A copy nobody read for this long is dropped from memory.
    pub idle: Millis,
    /// How many previous ETags we remember per key, to tell "router is behind" from "router is ahead".
    pub history: usize,
    /// Memory cap for bodies. The least recently read copies go first.
    pub max_bytes: usize,
    /// At most one "still in use" write to the store per key per this long.
    pub store_touch_every: Millis,
    /// Store records nobody read for this long are swept.
    pub store_idle: Millis,
    /// Sweep the store only if the CDN answered within this window, so an outage never deletes anything.
    pub sweep_only_if_cdn_answered_within: Millis,
    /// After a failed CDN request, wait this long before the next one for that key, doubling up to `retry_max`.
    pub retry_min: Millis,
    pub retry_max: Millis,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            fresh: 10_000,
            idle: 3_600_000,
            history: 16,
            max_bytes: 256 * 1024 * 1024,
            store_touch_every: 86_400_000,
            store_idle: 30 * 86_400_000,
            sweep_only_if_cdn_answered_within: 600_000,
            retry_min: 1_000,
            retry_max: 30_000,
        }
    }
}

/// What we cache by: the path plus a SHA-256 of the CDN key, so one key's
/// data is never handed to a request carrying another key. Has to be a real
/// hash: with a weak one, a crafted key could collide with someone else's.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key {
    pub path: String,
    pub cred: String,
}

impl Key {
    pub fn new(path: &str, cdn_key: &str) -> Key {
        let digest = Sha256::digest(cdn_key.as_bytes());
        let cred = digest.iter().map(|b| format!("{b:02x}")).collect();
        Key {
            path: path.to_string(),
            cred,
        }
    }
}

/// What a store keeps per key. Freshness never comes from here: a loaded
/// record always gets revalidated before it's trusted as current.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub etag: String,
    pub body: Bytes,
    pub used_at: Millis,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Upstream {
    Ok {
        etag: String,
        body: Bytes,
    },
    NotModified,
    NotFound,
    Unauthorized,
    /// 5xx, timeout, connection error. Never deletes anything.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    Ok {
        etag: String,
        body: Bytes,
    },
    NotModified,
    NotFound,
    Unauthorized,
    /// We have nothing and the CDN didn't answer. The router moves on to its next endpoint.
    Unavailable,
}

#[derive(Clone, Debug)]
pub enum Input {
    Request {
        id: ReqId,
        path: String,
        cdn_key: String,
        if_none_match: Option<String>,
    },
    Upstream {
        fetch: FetchId,
        result: Upstream,
    },
    /// `None` covers both "no record" and "store failed": either way we go to the CDN.
    StoreLoaded {
        key: Key,
        record: Option<Record>,
    },
    Tick,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Reply {
        id: ReqId,
        reply: Reply,
    },
    Fetch {
        fetch: FetchId,
        path: String,
        cdn_key: String,
        etag: Option<String>,
    },
    StoreLoad {
        key: Key,
    },
    StorePut {
        key: Key,
        record: Record,
    },
    /// Bump the record's `used_at` (never lower it).
    StoreTouch {
        key: Key,
        used_at: Millis,
    },
    StoreDelete {
        key: Key,
    },
    /// Everything stored under this credential (the key was revoked).
    StoreDeleteCred {
        cred: String,
    },
    /// Delete records whose `used_at` is older than this.
    StoreSweep {
        unused_before: Millis,
    },
}

struct Entry {
    etag: String,
    body: Bytes,
    validated_at: Millis,
    used_at: Millis,
    touched_at: Millis,
    /// Older ETags, oldest first.
    history: VecDeque<String>,
    /// Came from the store and the CDN hasn't confirmed it yet.
    unconfirmed: bool,
}

struct Waiter {
    id: ReqId,
    if_none_match: Option<String>,
    /// Input sequence number when the request arrived.
    seq: u64,
}

struct Flight {
    cdn_key: String,
    /// `None` while the store is being read.
    fetch: Option<FetchId>,
    /// Input sequence number when the fetch was sent.
    sent_seq: u64,
    waiters: Vec<Waiter>,
}

pub struct Proxy {
    cfg: Config,
    has_store: bool,
    entries: HashMap<Key, Entry>,
    flights: HashMap<Key, Flight>,
    fetches: HashMap<FetchId, Key>,
    next_fetch: FetchId,
    seq: u64,
    bytes: usize,
    last_cdn_answer: Option<Millis>,
    last_sweep: Millis,
    /// Per key, after a failed CDN request: (no new request before, current backoff).
    backoff: HashMap<Key, (Millis, Millis)>,
    /// Credentials the CDN answered 401 for. A stored copy is never served to them.
    revoked: std::collections::HashSet<String>,
}

enum Known {
    Current,
    Behind,
    Unknown,
}

impl Proxy {
    pub fn new(cfg: Config, has_store: bool) -> Proxy {
        Proxy {
            cfg,
            has_store,
            entries: HashMap::new(),
            flights: HashMap::new(),
            fetches: HashMap::new(),
            next_fetch: 1,
            seq: 0,
            bytes: 0,
            last_cdn_answer: None,
            last_sweep: 0,
            backoff: HashMap::new(),
            revoked: Default::default(),
        }
    }

    /// The ETag of the copy in memory, if any.
    pub fn cached_etag(&self, key: &Key) -> Option<&str> {
        self.entries.get(key).map(|e| e.etag.as_str())
    }

    pub fn handle(&mut self, now: Millis, input: Input) -> Vec<Action> {
        self.seq += 1;
        let mut out = Vec::new();
        match input {
            Input::Request {
                id,
                path,
                cdn_key,
                if_none_match,
            } => self.on_request(now, id, path, cdn_key, if_none_match, &mut out),
            Input::Upstream { fetch, result } => self.on_upstream(now, fetch, result, &mut out),
            Input::StoreLoaded { key, record } => self.on_store_loaded(now, key, record, &mut out),
            Input::Tick => self.on_tick(now, &mut out),
        }
        out
    }

    fn on_request(
        &mut self,
        now: Millis,
        id: ReqId,
        path: String,
        cdn_key: String,
        if_none_match: Option<String>,
        out: &mut Vec<Action>,
    ) {
        let key = Key::new(&path, &cdn_key);
        let waiter = Waiter {
            id,
            if_none_match,
            seq: self.seq,
        };
        let backing_off = self.backing_off(&key, now);

        let Some(entry) = self.entries.get_mut(&key) else {
            // Nothing in memory: share an existing load, or start one.
            if let Some(flight) = self.flights.get_mut(&key) {
                flight.waiters.push(waiter);
                return;
            }
            let mut flight = Flight {
                cdn_key,
                fetch: None,
                sent_seq: 0,
                waiters: vec![waiter],
            };
            if self.has_store {
                self.flights.insert(key.clone(), flight);
                out.push(Action::StoreLoad { key });
            } else if backing_off {
                // nothing to serve and the CDN just failed: let the router try its next endpoint
                out.push(Action::Reply {
                    id,
                    reply: Reply::Unavailable,
                });
            } else {
                self.send_fetch(&key, &mut flight, None, out);
                self.flights.insert(key, flight);
            }
            return;
        };

        entry.used_at = now;
        if self.has_store && now.saturating_sub(entry.touched_at) >= self.cfg.store_touch_every {
            entry.touched_at = now;
            out.push(Action::StoreTouch {
                key: key.clone(),
                used_at: now,
            });
        }
        let stale = entry.unconfirmed || now.saturating_sub(entry.validated_at) >= self.cfg.fresh;

        let known = known(entry, waiter.if_none_match.as_deref());
        // A fresh copy is answered from memory. A stale one is checked with the CDN
        // first, so every replica answers within `fresh` of the CDN, and replicas
        // can't drift apart. Only while the CDN is failing is the copy served as is.
        if matches!(known, Known::Current | Known::Behind) && (!stale || backing_off) {
            out.push(Action::Reply {
                id,
                reply: answer_known(entry, waiter.if_none_match.as_deref()),
            });
            return;
        }
        // The copy is stale, or the router holds a version we haven't seen
        // (most likely a newer one from another replica). Ask the CDN.
        if let Some(flight) = self.flights.get_mut(&key) {
            flight.waiters.push(waiter);
            return;
        }
        let etag = Some(entry.etag.clone());
        if backing_off {
            // can't ask the CDN right now, and can't tell which copy is newer
            out.push(Action::Reply {
                id,
                reply: Reply::NotModified,
            });
            return;
        }
        let mut flight = Flight {
            cdn_key,
            fetch: None,
            sent_seq: 0,
            waiters: vec![waiter],
        };
        self.send_fetch(&key, &mut flight, etag, out);
        self.flights.insert(key, flight);
    }

    fn backing_off(&self, key: &Key, now: Millis) -> bool {
        self.backoff.get(key).is_some_and(|(until, _)| now < *until)
    }

    fn send_fetch(
        &mut self,
        key: &Key,
        flight: &mut Flight,
        etag: Option<String>,
        out: &mut Vec<Action>,
    ) {
        let fetch = self.next_fetch;
        self.next_fetch += 1;
        self.fetches.insert(fetch, key.clone());
        flight.fetch = Some(fetch);
        flight.sent_seq = self.seq;
        out.push(Action::Fetch {
            fetch,
            path: key.path.clone(),
            cdn_key: flight.cdn_key.clone(),
            etag,
        });
    }

    fn on_store_loaded(
        &mut self,
        now: Millis,
        key: Key,
        record: Option<Record>,
        out: &mut Vec<Action>,
    ) {
        let Some(mut flight) = self.flights.remove(&key) else {
            return;
        };
        if flight.fetch.is_some() {
            // Not ours to answer; put it back.
            self.flights.insert(key, flight);
            return;
        }
        // A copy written before the key was revoked may still be in the store.
        let record = record.filter(|_| !self.revoked.contains(&key.cred));
        if let Some(record) = record {
            if !self.entries.contains_key(&key) {
                self.insert(now, key.clone(), record.etag, record.body, true);
                out.push(Action::StoreTouch {
                    key: key.clone(),
                    used_at: now,
                });
            }
        }
        // A stored copy may be old (a write that failed, another replica's slower
        // write), so it's never served as current: ask the CDN, and fall back to the
        // copy only if the CDN fails. While the CDN is already failing, use it now.
        if self.backing_off(&key, now) {
            for waiter in flight.waiters {
                let reply = match self.entries.get(&key) {
                    Some(entry) => match known(entry, waiter.if_none_match.as_deref()) {
                        Known::Unknown => Reply::NotModified,
                        _ => answer_known(entry, waiter.if_none_match.as_deref()),
                    },
                    None => Reply::Unavailable,
                };
                out.push(Action::Reply {
                    id: waiter.id,
                    reply,
                });
            }
            return;
        }
        let etag = self.entries.get(&key).map(|e| e.etag.clone());
        self.send_fetch(&key, &mut flight, etag, out);
        self.flights.insert(key, flight);
    }

    fn on_upstream(
        &mut self,
        now: Millis,
        fetch: FetchId,
        result: Upstream,
        out: &mut Vec<Action>,
    ) {
        let Some(key) = self.fetches.remove(&fetch) else {
            return;
        };
        let Some(flight) = self.flights.remove(&key) else {
            return;
        };

        let when_missing = match &result {
            Upstream::NotFound => Reply::NotFound,
            Upstream::Unauthorized => Reply::Unauthorized,
            _ => Reply::Unavailable,
        };
        let failed = matches!(result, Upstream::Failed);
        if failed {
            let backoff = match self.backoff.get(&key) {
                Some((_, b)) => (b * 2).min(self.cfg.retry_max),
                None => self.cfg.retry_min,
            };
            self.backoff.insert(key.clone(), (now + backoff, backoff));
        } else {
            self.backoff.remove(&key);
        }
        match result {
            Upstream::Unauthorized => {
                self.revoked.insert(key.cred.clone());
            }
            Upstream::Ok { .. } | Upstream::NotModified => {
                self.revoked.remove(&key.cred);
            }
            _ => {}
        }
        // "confirmed": the CDN just told us what's current for this key.
        let mut confirmed = false;
        match result {
            Upstream::Ok { etag, body } => {
                self.last_cdn_answer = Some(now);
                match self.entries.get_mut(&key) {
                    Some(entry) if entry.etag == etag => {
                        entry.validated_at = now;
                        entry.unconfirmed = false;
                        confirmed = true;
                    }
                    // An edge answered with a version we already moved past. Ignore it.
                    Some(entry) if entry.history.contains(&etag) => {}
                    Some(entry) => {
                        let old = std::mem::replace(&mut entry.etag, etag.clone());
                        entry.history.push_back(old);
                        while entry.history.len() > self.cfg.history {
                            entry.history.pop_front();
                        }
                        self.bytes = self.bytes - entry.body.len() + body.len();
                        entry.body = body.clone();
                        entry.validated_at = now;
                        entry.unconfirmed = false;
                        confirmed = true;
                        let used_at = entry.used_at;
                        self.put(&key, etag, body, used_at, out);
                    }
                    None => {
                        self.insert(now, key.clone(), etag.clone(), body.clone(), false);
                        confirmed = true;
                        self.put(&key, etag, body, now, out);
                    }
                }
            }
            Upstream::NotModified => {
                self.last_cdn_answer = Some(now);
                if let Some(entry) = self.entries.get_mut(&key) {
                    entry.validated_at = now;
                    entry.unconfirmed = false;
                    confirmed = true;
                }
            }
            Upstream::NotFound => {
                self.last_cdn_answer = Some(now);
                self.remove(&key);
                if self.has_store {
                    out.push(Action::StoreDelete { key: key.clone() });
                }
            }
            Upstream::Unauthorized => {
                self.last_cdn_answer = Some(now);
                let revoked: Vec<Key> = self
                    .entries
                    .keys()
                    .filter(|k| k.cred == key.cred)
                    .cloned()
                    .collect();
                for k in revoked {
                    self.remove(&k);
                }
                if self.has_store {
                    out.push(Action::StoreDeleteCred {
                        cred: key.cred.clone(),
                    });
                }
            }
            Upstream::Failed => {}
        }

        // The CDN failed and we have nothing: another replica may have written a copy
        // to the store since we last looked, so look once more before giving up.
        if failed
            && self.has_store
            && !flight.waiters.is_empty()
            && !self.entries.contains_key(&key)
        {
            self.flights.insert(
                key.clone(),
                Flight {
                    cdn_key: flight.cdn_key,
                    fetch: None,
                    sent_seq: 0,
                    waiters: flight.waiters,
                },
            );
            out.push(Action::StoreLoad { key });
            return;
        }

        let mut again = Vec::new();
        for waiter in flight.waiters {
            let reply = match self.entries.get(&key) {
                None => when_missing.clone(),
                Some(entry) => match known(entry, waiter.if_none_match.as_deref()) {
                    Known::Current | Known::Behind => {
                        answer_known(entry, waiter.if_none_match.as_deref())
                    }
                    // It arrived after this fetch went out, so the answer may predate the
                    // version it holds. Ask again.
                    Known::Unknown if confirmed && waiter.seq > flight.sent_seq => {
                        again.push(waiter);
                        continue;
                    }
                    // The CDN answered after the router got its version, so ours is newer.
                    Known::Unknown if confirmed => Reply::Ok {
                        etag: entry.etag.clone(),
                        body: entry.body.clone(),
                    },
                    // Can't tell which is newer: never move a router to a copy that might be older.
                    Known::Unknown => Reply::NotModified,
                },
            };
            out.push(Action::Reply {
                id: waiter.id,
                reply,
            });
        }
        if !again.is_empty() {
            let etag = self.entries.get(&key).map(|e| e.etag.clone());
            let mut flight = Flight {
                cdn_key: flight.cdn_key,
                fetch: None,
                sent_seq: 0,
                waiters: again,
            };
            self.send_fetch(&key, &mut flight, etag, out);
            self.flights.insert(key, flight);
        }
    }

    fn on_tick(&mut self, now: Millis, out: &mut Vec<Action>) {
        let idle: Vec<Key> = self
            .entries
            .iter()
            .filter(|(k, e)| {
                now.saturating_sub(e.used_at) >= self.cfg.idle && !self.flights.contains_key(*k)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in idle {
            self.remove(&key);
        }
        // ponytail: linear scan per eviction, fine for dozens of supergraphs; use an LRU list if it ever holds thousands.
        while self.bytes > self.cfg.max_bytes {
            let Some(key) = self
                .entries
                .iter()
                .filter(|(k, _)| !self.flights.contains_key(*k))
                .min_by_key(|(_, e)| e.used_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&key);
        }

        let cdn_recent = self
            .last_cdn_answer
            .is_some_and(|t| now.saturating_sub(t) < self.cfg.sweep_only_if_cdn_answered_within);
        if self.has_store
            && cdn_recent
            && now.saturating_sub(self.last_sweep) >= self.cfg.store_touch_every
        {
            self.last_sweep = now;
            out.push(Action::StoreSweep {
                unused_before: now.saturating_sub(self.cfg.store_idle),
            });
        }
    }

    fn insert(&mut self, now: Millis, key: Key, etag: String, body: Bytes, unconfirmed: bool) {
        self.bytes += body.len();
        self.entries.insert(
            key,
            Entry {
                etag,
                body,
                validated_at: now,
                used_at: now,
                touched_at: now,
                history: VecDeque::new(),
                unconfirmed,
            },
        );
    }

    fn remove(&mut self, key: &Key) {
        if let Some(entry) = self.entries.remove(key) {
            self.bytes -= entry.body.len();
        }
    }

    fn put(&self, key: &Key, etag: String, body: Bytes, used_at: Millis, out: &mut Vec<Action>) {
        if self.has_store {
            out.push(Action::StorePut {
                key: key.clone(),
                record: Record {
                    etag,
                    body,
                    used_at,
                },
            });
        }
    }
}

fn known(entry: &Entry, if_none_match: Option<&str>) -> Known {
    match if_none_match {
        None => Known::Behind,
        Some(etag) if etag == entry.etag => Known::Current,
        Some(etag) if entry.history.iter().any(|h| h == etag) => Known::Behind,
        Some(_) => Known::Unknown,
    }
}

fn answer_known(entry: &Entry, if_none_match: Option<&str>) -> Reply {
    if if_none_match == Some(entry.etag.as_str()) {
        Reply::NotModified
    } else {
        Reply::Ok {
            etag: entry.etag.clone(),
            body: entry.body.clone(),
        }
    }
}
