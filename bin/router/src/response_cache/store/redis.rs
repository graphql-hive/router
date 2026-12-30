use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering as AtomicOrdering},
        Arc, Mutex,
    },
    time::Duration,
};

use ahash::{HashMap as AHashMap, HashSet as AHashSet};

use bytes::{BufMut, Bytes, BytesMut};
use fred::types::scan::Scanner;
use fred::{
    prelude::{
        ClientLike, Config, Expiration, KeysInterface, LuaInterface, Pool, ReconnectPolicy, Server,
        ServerConfig, SortedSetsInterface,
    },
    types::{sorted_sets::Ordering, Builder, ExpireOptions},
};
use futures::{future::join_all, StreamExt};
use http::HeaderName;
use tracing::{info, warn};

use crate::{
    config::{
        primitives::value_or_expression::ValueOrExpression, response_cache::RedisStorageConfig,
    },
    executor::headers::cache_control::CacheControl,
    response_cache::{
        key::{VaryNames, KEY_FORMAT_VERSION},
        tags::Tag,
    },
    telemetry::{
        logging::targets, metrics::response_cache_metrics::ResponseCacheMetrics,
        utils::resolve_value_or_expression,
    },
};

use super::{
    now_millis, CacheTags, CachedEntry, EntryMeta, LookupKey, NewEntry, StoreError, Stored,
    VaryRecord, MARKER_LIFETIME_MS, MARKER_SLACK_MS, MAX_VARY_SETS,
};

/// The entry's state byte. Reads only serve `Confirmed` entries.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EntryState {
    Pending = 0,
    Confirmed = 1,
}

/// The index member that marks an invalidation. Its score is minus the invalidation time, so
/// cleanup by score never removes it.
const MARKER: &str = "\0inv";

/// How long a `pending` entry lives if its write never confirms it.
const PENDING_LEASE_MS: i64 = 10_000;

// The entry header: `[version][state][write token: u64 LE][meta length: u32 LE]`.
const STATE_AT: usize = 1;
const TOKEN_AT: usize = STATE_AT + 1;
const META_LEN_AT: usize = TOKEN_AT + 8;
const HEADER_LEN: usize = META_LEN_AT + 4;

/// Confirms a pending entry this write stored: checks the write token, flips the state byte
/// and sets the real expiry. Another write's entry under the same key is left alone.
/// `GETRANGE` reads just the token, not the body. Lua strings escape bytes in decimal.
const CONFIRM_SCRIPT: &str = r"
if redis.call('GETRANGE', KEYS[1], 2, 9) == ARGV[1] then
  redis.call('SETRANGE', KEYS[1], 1, '\1')
  redis.call('PEXPIREAT', KEYS[1], ARGV[2])
  return 1
end
return 0
";

/// Drops a pending entry this write stored, when one of its tags was invalidated.
const DROP_SCRIPT: &str = r"
if redis.call('GETRANGE', KEYS[1], 2, 9) == ARGV[1] then
  return redis.call('UNLINK', KEYS[1])
end
return 0
";

/// How long `required_to_start` waits for the first connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Index members read per `ZSCAN` page on invalidation, a hint Redis may go over.
const INVALIDATION_PAGE: u32 = 1000;

/// Failed reads and writes in a row before the cache stops sending to Redis.
const PAUSE_AFTER_FAILURES: u32 = 3;
/// While paused, Redis is pinged this often. The first answer resumes the cache.
// ponytail: fixed, not configurable. Make it a setting if 1s is wrong for someone.
const PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// Stops reads and writes after a few failures in a row, so a down or hanging Redis doesn't
/// make every request wait out `fetch_timeout`. Everything is a miss until a ping on a fixed
/// interval gets an answer, however Redis or the reconnects behave meanwhile.
#[derive(Default)]
struct Breaker {
    failures: AtomicU32,
    paused: AtomicBool,
    metrics: ResponseCacheMetrics,
}

impl Breaker {
    fn check(&self) -> Result<(), StoreError> {
        if self.paused.load(AtomicOrdering::Relaxed) {
            Err(StoreError::Unavailable)
        } else {
            Ok(())
        }
    }

    /// Returns true when this failure paused the cache, so the caller starts the probe.
    fn record<T>(&self, result: &Result<T, StoreError>) -> bool {
        match result {
            Ok(_) => {
                self.failures.store(0, AtomicOrdering::Relaxed);
                false
            }
            Err(_) => {
                let failures = self.failures.fetch_add(1, AtomicOrdering::Relaxed) + 1;
                let paused = failures >= PAUSE_AFTER_FAILURES
                    && !self.paused.swap(true, AtomicOrdering::AcqRel);
                if paused {
                    self.metrics.record_paused(true);
                }
                paused
            }
        }
    }

    fn resume(&self) {
        self.failures.store(0, AtomicOrdering::Relaxed);
        if self.paused.swap(false, AtomicOrdering::AcqRel) {
            self.metrics.record_paused(false);
        }
    }
}

pub struct RedisStore {
    pool: Pool,
    key_prefix: String,
    cluster: bool,
    /// `{subgraph}` in entry keys, so a subgraph's entries share a cluster slot.
    subgraph_hash_tag: bool,
    fetch_timeout: Duration,
    insert_timeout: Duration,
    invalidate_timeout: Duration,
    /// Indexes written to since the last cleanup.
    touched: Mutex<AHashSet<String>>,
    breaker: Arc<Breaker>,
}

impl RedisStore {
    pub async fn connect(
        config: &RedisStorageConfig,
        metrics: ResponseCacheMetrics,
    ) -> Result<Self, String> {
        let first = config
            .urls
            .first()
            .ok_or("response_cache.storage.redis.urls is empty")?;
        if config.urls.len() > 1 && !config.cluster {
            return Err(
                "response_cache.storage.redis.urls has several URLs, which only a cluster takes. \
                 Set `cluster: true`, or keep one URL"
                    .into(),
            );
        }
        if config.insert_timeout >= Duration::from_millis(PENDING_LEASE_MS as u64) {
            return Err(format!(
                "response_cache.storage.redis.insert_timeout must be under {PENDING_LEASE_MS}ms, \
                 how long a write's entry waits for it"
            ));
        }
        let mut fred_config = if config.cluster {
            Config::from_url_clustered(first)
        } else {
            Config::from_url(first)
        }
        .map_err(|e| format!("invalid Redis URL: {e}"))?;
        if let ServerConfig::Clustered { hosts, .. } = &mut fred_config.server {
            for url in &config.urls[1..] {
                let other = Config::from_url_clustered(url)
                    .map_err(|e| format!("invalid Redis URL: {e}"))?;
                if let ServerConfig::Clustered { hosts: more, .. } = other.server {
                    let new: Vec<Server> =
                        more.into_iter().filter(|h| !hosts.contains(h)).collect();
                    hosts.extend(new);
                }
            }
        }
        if let Some(username) = &config.username {
            fred_config.username = Some(resolve(username, "response_cache redis username")?);
        }
        if let Some(password) = &config.password {
            fred_config.password = Some(resolve(password, "response_cache redis password")?);
        }

        let pool = Builder::from_config(fred_config)
            // retry forever, from 100ms doubling up to 30s
            .set_policy(ReconnectPolicy::new_exponential(0, 100, 30_000, 2))
            .build_pool(config.pool_size.max(1))
            .map_err(|e| format!("failed to build the Redis pool: {e}"))?;

        if config.required_to_start {
            tokio::time::timeout(CONNECT_TIMEOUT, pool.init())
                .await
                .map_err(|_| "timed out connecting to Redis".to_string())?
                .map_err(|e| format!("failed to connect to Redis: {e}"))?;
        } else {
            // keeps reconnecting in the background. Until then, reads and writes time out
            // and count as misses and dropped entries.
            // the handle only reports how the task ended, dropping it doesn't stop it
            drop(pool.connect());
        }

        Ok(Self {
            pool,
            key_prefix: config.key_prefix.clone(),
            cluster: config.cluster,
            subgraph_hash_tag: config.subgraph_hash_tag,
            fetch_timeout: config.fetch_timeout,
            insert_timeout: config.insert_timeout,
            invalidate_timeout: config.invalidate_timeout,
            touched: Mutex::new(AHashSet::default()),
            breaker: Arc::new(Breaker {
                metrics: {
                    metrics.init_paused();
                    metrics
                },
                ..Breaker::default()
            }),
        })
    }

    fn key(&self, subgraph_name: &str, key: &LookupKey) -> String {
        entry_key(&self.key_prefix, self.subgraph_hash_tag, subgraph_name, key)
    }

    pub async fn get_many(
        &self,
        subgraph_name: &str,
        keys: &[LookupKey<'_>],
    ) -> Result<Vec<Option<Stored>>, StoreError> {
        let names: Vec<String> = keys.iter().map(|k| self.key(subgraph_name, k)).collect();
        let read = async {
            if self.cluster && !self.subgraph_hash_tag {
                // keys fall into different slots, so no MGET
                join_all(
                    names
                        .iter()
                        .map(|name| self.pool.get::<Option<Bytes>, _>(name)),
                )
                .await
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
            } else {
                self.pool.mget::<Vec<Option<Bytes>>, _>(names).await
            }
        };
        let values = self
            .guarded(tokio::time::timeout(self.fetch_timeout, read))
            .await?;
        Ok(values
            .into_iter()
            .map(|value| value.and_then(decode))
            .collect())
    }

    /// Untagged entries and records are written `confirmed` in one `SET`. Tagged entries take
    /// three round trips: index and store a `pending` entry, check the markers, then confirm
    /// or drop it.
    pub async fn write(
        &self,
        subgraph_name: &str,
        entries: Vec<NewEntry>,
        lookup_started: u64,
    ) -> Result<(), StoreError> {
        let now = now_millis();
        // each key with its value and expiry
        let mut plain: Vec<(String, Bytes, u64)> = Vec::new();
        let mut tagged = Vec::new();
        for mut new in entries {
            if new.entry.meta.expires_at <= now {
                continue;
            }
            let record = new.record.take();
            let key = |digest: &[u8; 32]| {
                self.key(
                    subgraph_name,
                    &LookupKey {
                        digest,
                        kind: new.kind,
                        type_name: &new.type_name,
                        scoped: new.scoped,
                    },
                )
            };
            if let Some((digest, record)) = record {
                plain.push((key(&digest), encode_record(&record), record.expires_at));
            }
            let key = key(&new.digest);
            if new.tags.is_empty() {
                // only pending entries' tokens are ever checked
                let value = encode(EntryState::Confirmed, 0, &new.entry);
                plain.push((key, value, new.entry.meta.expires_at));
            } else {
                tagged.push((key, new));
            }
        }
        let write = async {
            if !plain.is_empty() {
                let pipeline = self.pool.next().pipeline();
                for (key, value, expires_at) in plain {
                    // a record outlives its variant, which is still live
                    let ttl = expires_at - now;
                    let _: () = pipeline
                        .set(key, value, Some(Expiration::PX(ttl as i64)), None, false)
                        .await?;
                }
                pipeline.all::<Vec<fred::types::Value>>().await?;
            }
            if !tagged.is_empty() {
                self.write_tagged(tagged, lookup_started).await?;
            }
            Ok::<(), fred::error::Error>(())
        };
        self.guarded(tokio::time::timeout(self.insert_timeout, write))
            .await
    }

    /// Runs a read or write unless the cache is paused, and counts its failure. Invalidations
    /// and cleanup aren't guarded: they're rare, and their caller should see them fail.
    async fn guarded<T>(
        &self,
        operation: impl std::future::Future<
            Output = Result<Result<T, fred::error::Error>, tokio::time::error::Elapsed>,
        >,
    ) -> Result<T, StoreError> {
        self.breaker.check()?;
        let result = match operation.await {
            Ok(result) => result.map_err(StoreError::from),
            Err(_) => Err(StoreError::Timeout),
        };
        if self.breaker.record(&result) {
            self.spawn_probe();
        }
        result
    }

    /// Pings Redis every `PROBE_INTERVAL` until it answers, then resumes the cache.
    fn spawn_probe(&self) {
        warn!(
            target: targets::CORE,
            "response cache paused after {PAUSE_AFTER_FAILURES} Redis failures in a row, every lookup is a miss until Redis answers"
        );
        let pool = self.pool.clone();
        let breaker = Arc::clone(&self.breaker);
        let timeout = self.fetch_timeout;
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(PROBE_INTERVAL);
            interval.tick().await;
            loop {
                interval.tick().await;
                let ping = pool.next().ping::<()>(None);
                if matches!(tokio::time::timeout(timeout, ping).await, Ok(Ok(()))) {
                    breaker.resume();
                    info!(target: targets::CORE, "response cache resumed, Redis answers again");
                    return;
                }
            }
        });
    }

    async fn write_tagged(
        &self,
        entries: Vec<(String, NewEntry)>,
        lookup_started: u64,
    ) -> Result<(), fred::error::Error> {
        // members of each index, scored by expiry, and the index's latest member
        let mut indexes: AHashMap<String, (Vec<(f64, String)>, u64)> = AHashMap::default();
        for (key, new) in &entries {
            let expires_at = new.entry.meta.expires_at;
            for tag in &new.tags {
                let (members, latest) = indexes.entry(self.index_key(tag)).or_default();
                members.push((expires_at as f64, key.clone()));
                *latest = (*latest).max(expires_at);
            }
        }

        // 1. index and store, one ZADD per index however many entries it gets
        let tokens: Vec<u64> = entries.iter().map(|_| rand::random()).collect();
        let pipeline = self.pool.next().pipeline();
        for (index, (members, latest)) in &mut indexes {
            let _: () = pipeline
                .zadd(
                    index.as_str(),
                    None,
                    Some(Ordering::GreaterThan),
                    false,
                    false,
                    std::mem::take(members),
                )
                .await?;
            // one second past its latest member
            let at = (*latest / 1000 + 2) as i64;
            let _: () = pipeline
                .expire_at(index.as_str(), at, Some(ExpireOptions::NX))
                .await?;
            let _: () = pipeline
                .expire_at(index.as_str(), at, Some(ExpireOptions::GT))
                .await?;
        }
        for ((key, new), token) in entries.iter().zip(&tokens) {
            let value = encode(EntryState::Pending, *token, &new.entry);
            let _: () = pipeline
                .set(
                    key.as_str(),
                    value,
                    Some(Expiration::PX(PENDING_LEASE_MS)),
                    None,
                    false,
                )
                .await?;
        }
        pipeline.all::<Vec<fred::types::Value>>().await?;

        // 2. check markers
        let names: Vec<&String> = indexes.keys().collect();
        let pipeline = self.pool.next().pipeline();
        for name in &names {
            let _: () = pipeline.zscore(name.as_str(), MARKER).await?;
        }
        let scores: Vec<Option<f64>> = pipeline.all().await?;
        let invalidated: AHashSet<&str> = names
            .iter()
            .zip(scores)
            .filter(|(_, score)| {
                // the marker's score is minus the invalidation time
                score.is_some_and(|score| (-score) as u64 + MARKER_SLACK_MS > lookup_started)
            })
            .map(|(name, _)| name.as_str())
            .collect();

        // 3. confirm or drop, each checking the write token. Sent at once, so it's one round
        // trip, though not one pipeline: pipelines don't take scripts.
        let scripts = entries.iter().zip(&tokens).map(|((key, new), token)| {
            let token = fred::types::Value::Bytes(Bytes::copy_from_slice(&token.to_le_bytes()));
            // index keys are only built again in the rare case of an invalidation
            let dropped = !invalidated.is_empty()
                && new
                    .tags
                    .iter()
                    .any(|tag| invalidated.contains(self.index_key(tag).as_str()));
            async move {
                if dropped {
                    self.pool
                        .eval::<fred::types::Value, _, _, _>(DROP_SCRIPT, key.as_str(), vec![token])
                        .await
                } else {
                    self.pool
                        .eval::<fred::types::Value, _, _, _>(
                            CONFIRM_SCRIPT,
                            key.as_str(),
                            vec![
                                token,
                                fred::types::Value::Integer(new.entry.meta.expires_at as i64),
                            ],
                        )
                        .await
                }
            }
        });
        for result in join_all(scripts).await {
            result?;
        }

        let mut touched = self.touched.lock().expect("touched indexes lock");
        touched.extend(indexes.into_keys());
        Ok(())
    }

    /// Sets a marker on each tag's index, then unlinks its members a page at a time. Members
    /// stay in the index, so a concurrent write isn't raced; cleanup removes them once they
    /// expire. `invalidate_timeout` applies to each round trip, so a big index still finishes,
    /// and one that times out part-way is safe to send again: the markers are already set.
    pub async fn invalidate(&self, tags: &[Tag]) -> Result<u64, StoreError> {
        let names: Vec<String> = tags.iter().map(|tag| self.index_key(tag)).collect();
        let now = now_millis();
        let pipeline = self.pool.next().pipeline();
        let marker_expiry = ((now + MARKER_LIFETIME_MS) / 1000 + 1) as i64;
        for name in &names {
            let _: () = pipeline
                .zadd(
                    name.as_str(),
                    None,
                    None,
                    false,
                    false,
                    vec![(-(now as f64), MARKER)],
                )
                .await?;
            let _: () = pipeline
                .expire_at(name.as_str(), marker_expiry, Some(ExpireOptions::NX))
                .await?;
            let _: () = pipeline
                .expire_at(name.as_str(), marker_expiry, Some(ExpireOptions::GT))
                .await?;
        }
        self.within_invalidate_timeout(pipeline.all::<Vec<fred::types::Value>>())
            .await?;

        let mut removed = 0;
        for name in &names {
            removed += self.unlink_members(name).await?;
        }
        Ok(removed)
    }

    /// Unlinks the entries indexed under `name`, `INVALIDATION_PAGE` members at a time. An
    /// entry under several tags counts once: the later unlinks find it gone.
    async fn unlink_members(&self, name: &str) -> Result<u64, StoreError> {
        let pages = self.pool.next().zscan(name, "*", Some(INVALIDATION_PAGE));
        let mut pages = std::pin::pin!(pages);
        let mut removed = 0;
        loop {
            let page = tokio::time::timeout(self.invalidate_timeout, pages.next())
                .await
                .map_err(|_| StoreError::Timeout)?;
            let Some(page) = page else {
                return Ok(removed);
            };
            let mut page = page?;
            let keys: Vec<String> = page
                .take_results()
                .into_iter()
                .flatten()
                .filter_map(|(member, _)| member.into_string())
                .filter(|member| member != MARKER)
                .collect();
            if !keys.is_empty() {
                // one key per command, keys of a cluster sit in different slots
                let pipeline = self.pool.next().pipeline();
                for key in &keys {
                    let _: () = pipeline.unlink(key.as_str()).await?;
                }
                let unlinked: Vec<u64> = self.within_invalidate_timeout(pipeline.all()).await?;
                removed += unlinked.into_iter().sum::<u64>();
            }
            page.next();
        }
    }

    async fn within_invalidate_timeout<T, E: Into<StoreError>>(
        &self,
        operation: impl std::future::Future<Output = Result<T, E>>,
    ) -> Result<T, StoreError> {
        tokio::time::timeout(self.invalidate_timeout, operation)
            .await
            .map_err(|_| StoreError::Timeout)?
            .map_err(Into::into)
    }

    /// Removes members that expired over `MARKER_SLACK_MS` ago from the indexes this router
    /// wrote to since the last run. The markers have negative scores, so they stay.
    pub async fn cleanup(&self) {
        let touched: Vec<String> = {
            let mut touched = self.touched.lock().expect("touched indexes lock");
            touched.drain().collect()
        };
        if touched.is_empty() {
            return;
        }
        // Redis expires an entry by its own clock. a router whose clock runs ahead would take
        // a live entry out of the index, and an invalidation would then miss it
        let expired_before = now_millis().saturating_sub(MARKER_SLACK_MS) as f64;
        let pipeline = self.pool.next().pipeline();
        for name in &touched {
            let _: Result<(), _> = pipeline
                .zremrangebyscore(name.as_str(), 0.0, expired_before)
                .await;
        }
        if let Err(error) = pipeline.all::<Vec<fred::types::Value>>().await {
            warn!(target: targets::CORE, %error, "response cache index cleanup failed");
        }
    }

    fn index_key(&self, tag: &Tag) -> String {
        format!("{}{}:idx:{tag}", self.key_prefix, KEY_FORMAT_VERSION)
    }
}

/// `{key_prefix}1:{subgraph}:{kind}:{type}:{hex digest}[:s]`. With `hash_tag`, the subgraph
/// is written in braces, Redis's hash tag, so all its entries share a cluster slot.
pub fn entry_key(prefix: &str, hash_tag: bool, subgraph_name: &str, key: &LookupKey) -> String {
    // one allocation, no `format!` machinery: this runs for every key of every lookup
    const _: () = assert!(
        KEY_FORMAT_VERSION < 10,
        "the version is written as one digit"
    );
    let mut out = String::with_capacity(
        // the hex digest, plus the version, the separators and the rest, with room to spare
        prefix.len() + subgraph_name.len() + key.type_name.len() + 2 * blake3::OUT_LEN + 16,
    );
    out.push_str(prefix);
    out.push(char::from(b'0' + KEY_FORMAT_VERSION));
    out.push(':');
    if hash_tag {
        out.push('{');
    }
    out.push_str(subgraph_name);
    if hash_tag {
        out.push('}');
    }
    out.push(':');
    out.push_str(key.kind.as_str());
    out.push(':');
    out.push_str(key.type_name);
    out.push(':');
    out.push_str(&blake3::Hash::from_bytes(*key.digest).to_hex());
    if key.scoped {
        out.push_str(":s");
    }
    out
}

fn resolve(value: &ValueOrExpression<String>, context: &str) -> Result<String, String> {
    resolve_value_or_expression(value, context).map_err(|e| e.to_string())
}

// The value's first byte. A router reads only the kinds it knows, the rest are misses. Before
// `Vary` support, routers knew only `ENTRY`, and the decoder takes everything in the meta
// block after its fixed part as cache tags, so nothing can be appended there: an entry that
// varied, and a record, are kinds of their own. Every other entry keeps the old format, so a
// deploy doesn't empty the cache.
/// A response.
const ENTRY: u8 = 1;
/// A response that varied on request headers: its names follow the meta block's fixed part.
const VARIED_ENTRY: u8 = 2;
/// A [`VaryRecord`], no body.
const VARY_RECORD: u8 = 3;

/// The header, then `[meta][body]`. The state byte has a fixed offset, so the confirm
/// script can flip it with `SETRANGE`.
pub fn encode(state: EntryState, write_token: u64, entry: &CachedEntry) -> Bytes {
    let meta = &entry.meta;
    let varied = !meta.vary.is_empty();
    let names_len = if varied { names_len(&meta.vary) } else { 0 };
    let meta_len = META_FIXED_LEN + names_len + meta.cache_tags.as_bytes().len();
    let mut buf = BytesMut::with_capacity(HEADER_LEN + meta_len + entry.body.len());
    buf.put_u8(if varied { VARIED_ENTRY } else { ENTRY });
    buf.put_u8(state as u8);
    buf.put_u64_le(write_token);
    buf.put_u32_le(meta_len as u32);
    put_meta(meta, &mut buf);
    buf.put_slice(&entry.body);
    buf.freeze()
}

/// A record in the entries' header, always confirmed: `[expires_at][set count]`, then each
/// set of names.
pub fn encode_record(record: &VaryRecord) -> Bytes {
    let meta_len = 8 + 4 + record.sets.iter().map(names_len).sum::<usize>();
    let mut buf = BytesMut::with_capacity(HEADER_LEN + meta_len);
    buf.put_u8(VARY_RECORD);
    buf.put_u8(EntryState::Confirmed as u8);
    buf.put_u64_le(0);
    buf.put_u32_le(meta_len as u32);
    buf.put_u64_le(record.expires_at);
    buf.put_u32_le(record.sets.len() as u32);
    for set in &record.sets {
        put_names(set, &mut buf);
    }
    buf.freeze()
}

/// `None` for a pending entry, an unknown kind, or bytes that don't decode. The body is
/// sliced out without a copy.
pub fn decode(bytes: Bytes) -> Option<Stored> {
    if bytes.len() < HEADER_LEN || bytes[STATE_AT] != EntryState::Confirmed as u8 {
        return None;
    }
    let kind = bytes[0];
    if ![ENTRY, VARIED_ENTRY, VARY_RECORD].contains(&kind) {
        return None;
    }
    let meta_len = u32::from_le_bytes(bytes[META_LEN_AT..HEADER_LEN].try_into().ok()?) as usize;
    let meta_end = HEADER_LEN.checked_add(meta_len)?;
    if bytes.len() < meta_end {
        return None;
    }
    let stored = if kind == VARY_RECORD {
        read_record(&bytes[HEADER_LEN..meta_end]).map(|record| Stored::Record(Arc::new(record)))
    } else {
        read_meta(&bytes, HEADER_LEN, meta_end, kind == VARIED_ENTRY).map(|meta| {
            Stored::Entry(Arc::new(CachedEntry {
                meta,
                body: bytes.slice(meta_end..),
            }))
        })
    };
    if stored.is_none() {
        warn!(target: targets::CORE, "response cache entry has unreadable metadata");
    }
    stored
}

/// The bytes [`put_names`] writes.
fn names_len(names: &VaryNames) -> usize {
    4 + names
        .iter()
        .map(|name| 4 + name.as_str().len())
        .sum::<usize>()
}

/// `[count]`, then each name as `[length][bytes]`, all `u32 LE`.
fn put_names(names: &VaryNames, buf: &mut BytesMut) {
    buf.put_u32_le(names.len() as u32);
    for name in names.iter() {
        buf.put_u32_le(name.as_str().len() as u32);
        buf.put_slice(name.as_str().as_bytes());
    }
}

/// Names as [`put_names`] wrote them, and what follows them.
fn read_names(bytes: &[u8]) -> Option<(VaryNames, &[u8])> {
    let (count, mut rest) = bytes.split_first_chunk::<4>()?;
    let count = u32::from_le_bytes(*count) as usize;
    // a damaged count can't make a big allocation, each name takes at least 4 bytes
    let mut names = Vec::with_capacity(count.min(rest.len() / 4));
    for _ in 0..count {
        let (len, tail) = rest.split_first_chunk::<4>()?;
        let (name, tail) = tail.split_at_checked(u32::from_le_bytes(*len) as usize)?;
        names.push(HeaderName::from_bytes(name).ok()?);
        rest = tail;
    }
    Some((VaryNames::new(names), rest))
}

fn read_record(meta: &[u8]) -> Option<VaryRecord> {
    let (expires_at, rest) = meta.split_first_chunk::<8>()?;
    let (count, mut rest) = rest.split_first_chunk::<4>()?;
    let count = u32::from_le_bytes(*count) as usize;
    let mut sets = Vec::with_capacity(count.min(MAX_VARY_SETS));
    for _ in 0..count {
        let (set, tail) = read_names(rest)?;
        sets.push(set);
        rest = tail;
    }
    Some(VaryRecord {
        expires_at: u64::from_le_bytes(*expires_at),
        sets,
    })
}

// The meta block's fixed part: stored_at, expires_at, age, flags, then the four optional
// `Cache-Control` numbers.
const STORED_AT: usize = 0;
const EXPIRES_AT: usize = STORED_AT + 8;
const AGE_AT: usize = EXPIRES_AT + 8;
const FLAGS_AT: usize = AGE_AT + 4;
const NUMBERS_AT: usize = FLAGS_AT + 2;
const META_FIXED_LEN: usize = NUMBERS_AT + 4 * 4;
/// The flag bit saying the first number is set; the other three follow it.
const FIRST_NUMBER_FLAG: u16 = 11;

/// The flag bits: `Cache-Control`'s booleans, the entry's two, then which numbers are set.
fn meta_flags(meta: &EntryMeta) -> u16 {
    let cc = &meta.cache_control;
    [
        cc.no_store,
        cc.no_cache,
        cc.must_revalidate,
        cc.proxy_revalidate,
        cc.must_understand,
        cc.no_transform,
        cc.immutable,
        cc.is_private,
        cc.is_public,
        meta.from_fallback,
        meta.private,
        cc.max_age.is_some(),
        cc.s_maxage.is_some(),
        cc.stale_while_revalidate.is_some(),
        cc.stale_if_error.is_some(),
    ]
    .into_iter()
    .enumerate()
    .fold(0, |flags, (bit, set)| flags | (u16::from(set) << bit))
}

/// Fixed-size fields, the names it varied on when there are any, then each cache tag as
/// `[length: u32 LE][bytes]`. A JSON meta block cost as much to read as the rest of a hit, so
/// it's written by hand.
fn put_meta(meta: &EntryMeta, buf: &mut BytesMut) {
    let cc = &meta.cache_control;
    buf.put_u64_le(meta.stored_at);
    buf.put_u64_le(meta.expires_at);
    buf.put_u32_le(meta.age);
    buf.put_u16_le(meta_flags(meta));
    for number in [
        cc.max_age,
        cc.s_maxage,
        cc.stale_while_revalidate,
        cc.stale_if_error,
    ] {
        buf.put_u32_le(number.unwrap_or(0));
    }
    if !meta.vary.is_empty() {
        put_names(&meta.vary, buf);
    }
    buf.put_slice(meta.cache_tags.as_bytes());
}

/// The meta block is `bytes[start..end]`, with names after the fixed part when `varied`.
/// Cache tags stay a slice of `bytes`.
fn read_meta(bytes: &Bytes, start: usize, end: usize, varied: bool) -> Option<EntryMeta> {
    let fixed_end = start.checked_add(META_FIXED_LEN).filter(|at| *at <= end)?;
    let fixed = &bytes[start..fixed_end];
    let (vary, tags_start) = if varied {
        let (names, rest) = read_names(&bytes[fixed_end..end])?;
        (names, end - rest.len())
    } else {
        (VaryNames::default(), fixed_end)
    };
    let u64_at = |at: usize| u64::from_le_bytes(fixed[at..at + 8].try_into().unwrap());
    let u32_at = |at: usize| u32::from_le_bytes(fixed[at..at + 4].try_into().unwrap());
    let flags = u16::from_le_bytes([fixed[FLAGS_AT], fixed[FLAGS_AT + 1]]);
    let flag = |bit: u16| flags & (1 << bit) != 0;
    let number = |index: usize| {
        flag(FIRST_NUMBER_FLAG + index as u16).then(|| u32_at(NUMBERS_AT + index * 4))
    };
    let cache_tags = CacheTags::from_encoded(bytes.slice(tags_start..end));
    Some(EntryMeta {
        stored_at: u64_at(STORED_AT),
        expires_at: u64_at(EXPIRES_AT),
        age: u32_at(AGE_AT),
        cache_control: CacheControl {
            no_store: flag(0),
            no_cache: flag(1),
            must_revalidate: flag(2),
            proxy_revalidate: flag(3),
            must_understand: flag(4),
            no_transform: flag(5),
            immutable: flag(6),
            is_private: flag(7),
            is_public: flag(8),
            max_age: number(0),
            s_maxage: number(1),
            stale_while_revalidate: number(2),
            stale_if_error: number(3),
        },
        from_fallback: flag(9),
        private: flag(10),
        cache_tags,
        vary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> CachedEntry {
        CachedEntry {
            meta: EntryMeta {
                stored_at: 1,
                expires_at: 2,
                age: 3,
                cache_control: CacheControl {
                    is_public: true,
                    must_revalidate: true,
                    max_age: Some(60),
                    stale_if_error: Some(0),
                    ..Default::default()
                },
                from_fallback: true,
                private: false,
                cache_tags: CacheTags::new(["products", "", "zażółć"]),
                vary: VaryNames::default(),
            },
            body: Bytes::from_static(br#"{"data":{"a":1}}"#),
        }
    }

    fn decode_entry(bytes: Bytes) -> Option<Arc<CachedEntry>> {
        match decode(bytes)? {
            Stored::Entry(entry) => Some(entry),
            Stored::Record(_) => panic!("a record"),
        }
    }

    /// A confirmed entry reads back as it was written, anything else is a miss. The scripts
    /// read the token and flip the state where `encode` puts them.
    #[test]
    fn entries_round_trip_and_only_confirmed_ones_are_read() {
        let decoded = decode_entry(encode(EntryState::Confirmed, 42, &entry())).unwrap();
        assert_eq!(decoded.meta, entry().meta);
        assert_eq!(decoded.body, entry().body);

        // pending, garbage, another version and a truncated entry are misses
        assert!(decode(encode(EntryState::Pending, 42, &entry())).is_none());
        assert!(decode(Bytes::from_static(b"nope")).is_none());
        let mut wrong_version = encode(EntryState::Confirmed, 42, &entry()).to_vec();
        wrong_version[0] = 99;
        assert!(decode(Bytes::from(wrong_version)).is_none());
        let truncated = encode(EntryState::Confirmed, 42, &entry()).slice(..20);
        assert!(decode(truncated).is_none());

        // the scripts hardcode these offsets
        assert_eq!((STATE_AT, TOKEN_AT, META_LEN_AT - 1), (1, 2, 9));
        assert_eq!(EntryState::Confirmed as u8, 1);
        // what the confirm script does, by hand
        let mut pending = encode(EntryState::Pending, 42, &entry()).to_vec();
        assert_eq!(pending[2..=9], 42u64.to_le_bytes());
        pending[1] = 1;
        assert!(decode(Bytes::from(pending)).is_some());
    }

    /// What a router before `Vary` support reads: the first byte must be 1, and everything
    /// after the meta block's fixed part is cache tags.
    fn old_decode(bytes: &[u8]) -> Option<(Vec<String>, &[u8])> {
        if bytes[0] != 1 || bytes[STATE_AT] != 1 {
            return None;
        }
        let meta_len = u32::from_le_bytes(bytes[META_LEN_AT..HEADER_LEN].try_into().unwrap());
        let meta_end = HEADER_LEN + meta_len as usize;
        let tags = CacheTags::from_encoded(Bytes::copy_from_slice(
            &bytes[HEADER_LEN + META_FIXED_LEN..meta_end],
        ));
        Some((tags.iter().map(String::from).collect(), &bytes[meta_end..]))
    }

    /// An entry that varied and a record round trip, and a router before them misses both,
    /// while it still reads every other entry.
    #[test]
    fn varied_entries_and_records_are_misses_for_older_routers() {
        let names = |names: &[&'static str]| {
            VaryNames::new(names.iter().map(|name| HeaderName::from_static(name)))
        };
        let plain = encode(EntryState::Confirmed, 0, &entry());
        let (tags, body) = old_decode(&plain).unwrap();
        assert_eq!(tags, ["products", "", "zażółć"]);
        assert_eq!(body, &entry().body[..]);

        let mut varied = entry();
        varied.meta.vary = names(&["accept-language", "x-tenant"]);
        let bytes = encode(EntryState::Confirmed, 0, &varied);
        assert!(old_decode(&bytes).is_none());
        let decoded = decode_entry(bytes).unwrap();
        assert_eq!(decoded.meta, varied.meta);
        assert_eq!(decoded.body, varied.body);
        // a pending one is a miss too, and the scripts' offsets hold
        let pending = encode(EntryState::Pending, 42, &varied);
        assert_eq!(pending[2..=9], 42u64.to_le_bytes());
        assert!(decode(pending).is_none());

        let record = VaryRecord {
            expires_at: 1234,
            sets: vec![names(&["x-tenant"]), names(&["x-region", "x-tenant"])],
        };
        let bytes = encode_record(&record);
        assert!(old_decode(&bytes).is_none());
        match decode(bytes.clone()) {
            Some(Stored::Record(decoded)) => assert_eq!(*decoded, record),
            _ => panic!("not a record"),
        }
        // damaged names are a miss
        assert!(decode(bytes.slice(..bytes.len() - 1)).is_none());
        let mut bad = bytes.to_vec();
        let at = bad.len() - 1;
        bad[at] = b' ';
        assert!(decode(Bytes::from(bad)).is_none());
    }

    #[test]
    fn hash_tag_wraps_the_subgraph() {
        let key = LookupKey {
            digest: &[0; 32],
            kind: crate::response_cache::key::FetchKind::Entity,
            type_name: "Product",
            scoped: true,
        };
        let zeros = "0".repeat(64);
        assert_eq!(
            entry_key("p:", false, "products", &key),
            format!("p:1:products:entity:Product:{zeros}:s")
        );
        assert_eq!(
            entry_key("p:", true, "products", &key),
            format!("p:1:{{products}}:entity:Product:{zeros}:s")
        );
    }

    fn config(extra: serde_json::Value) -> RedisStorageConfig {
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
        let mut config = serde_json::json!({ "urls": [url], "required_to_start": true });
        config
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(config).unwrap()
    }

    #[tokio::test]
    async fn several_urls_need_a_cluster_and_writes_fit_the_lease() {
        let several = config(serde_json::json!({
            "urls": ["redis://a:6379", "redis://b:6379"],
        }));
        let error = RedisStore::connect(&several, Default::default())
            .await
            .err()
            .unwrap();
        assert!(error.contains("only a cluster takes"), "{error}");
        let slow = config(serde_json::json!({ "insert_timeout": "10s" }));
        let error = RedisStore::connect(&slow, Default::default())
            .await
            .err()
            .unwrap();
        assert!(error.contains("insert_timeout"), "{error}");
    }

    /// Needs a Redis 7 at `REDIS_URL`.
    #[tokio::test]
    #[ignore = "needs a Redis at REDIS_URL"]
    async fn invalidation_pages_through_a_big_index() {
        let prefix = format!("paging-test-{}:", rand::random::<u32>());
        let store = RedisStore::connect(
            &config(serde_json::json!({ "key_prefix": prefix })),
            Default::default(),
        )
        .await
        .unwrap();
        let tag = Tag::Subgraph("products".into());
        let expires_at = now_millis() + 60_000;
        let new = |i: u32| {
            let mut digest = [0; 32];
            digest[..4].copy_from_slice(&i.to_le_bytes());
            let mut entry = entry();
            entry.meta.expires_at = expires_at;
            NewEntry {
                digest,
                kind: crate::response_cache::key::FetchKind::Root,
                type_name: "Query".into(),
                scoped: false,
                tags: vec![tag.clone()],
                entry,
                record: None,
            }
        };
        for start in (0..2500).step_by(500) {
            let batch = (start..start + 500).map(new).collect();
            store.write("products", batch, now_millis()).await.unwrap();
        }
        assert_eq!(
            store.invalidate(std::slice::from_ref(&tag)).await.unwrap(),
            2500
        );
        // the members stay in the index, their keys are gone
        assert_eq!(store.invalidate(&[tag]).await.unwrap(), 0);
    }

    /// Needs a Redis 7 at `REDIS_URL`.
    #[tokio::test]
    #[ignore = "needs a Redis at REDIS_URL"]
    async fn invalidation_drops_writes_that_started_before_it() {
        let prefix = format!("stale-write-test-{}:", rand::random::<u32>());
        let store = RedisStore::connect(
            &config(serde_json::json!({ "key_prefix": prefix })),
            Default::default(),
        )
        .await
        .unwrap();
        let tag = Tag::Subgraph("products".into());
        let new = || {
            let mut entry = entry();
            entry.meta.expires_at = now_millis() + 60_000;
            NewEntry {
                digest: [7; 32],
                kind: crate::response_cache::key::FetchKind::Root,
                type_name: "Query".into(),
                scoped: false,
                tags: vec![tag.clone()],
                entry,
                record: None,
            }
        };
        let lookup = LookupKey {
            digest: &[7; 32],
            kind: crate::response_cache::key::FetchKind::Root,
            type_name: "Query",
            scoped: false,
        };
        let key = store.key("products", &lookup);
        let found = || async {
            store
                .get_many("products", std::slice::from_ref(&lookup))
                .await
                .unwrap()[0]
                .is_some()
        };

        let started = now_millis();
        store.write("products", vec![new()], started).await.unwrap();
        assert!(found().await);
        assert_eq!(
            store.invalidate(std::slice::from_ref(&tag)).await.unwrap(),
            1
        );
        // a write whose lookup started before the invalidation is dropped, pending entry too
        store.write("products", vec![new()], started).await.unwrap();
        assert!(!found().await);
        assert!(!store.pool.exists::<bool, _>(key.as_str()).await.unwrap());
        // one that started well after it is stored
        store
            .write("products", vec![new()], now_millis() + MARKER_SLACK_MS)
            .await
            .unwrap();
        assert!(found().await);
        store.invalidate(&[tag]).await.unwrap();
    }

    /// Needs a Redis 7 at `REDIS_URL`.
    #[tokio::test]
    #[ignore = "needs a Redis at REDIS_URL"]
    async fn variants_are_written_with_their_record() {
        let prefix = format!("vary-test-{}:", rand::random::<u32>());
        let store = RedisStore::connect(
            &config(serde_json::json!({ "key_prefix": prefix })),
            Default::default(),
        )
        .await
        .unwrap();
        let tag = Tag::Subgraph("products".into());
        let tenant = VaryNames::new([HeaderName::from_static("x-tenant")]);
        let mut entry = entry();
        entry.meta.expires_at = now_millis() + 60_000;
        entry.meta.vary = tenant.clone();
        let record = VaryRecord::merged(tenant.clone(), entry.meta.expires_at, None);
        let new = NewEntry {
            digest: [5; 32],
            kind: crate::response_cache::key::FetchKind::Root,
            type_name: "Query".into(),
            scoped: false,
            tags: vec![tag.clone()],
            entry,
            record: Some(([6; 32], record.clone())),
        };
        store
            .write("products", vec![new], now_millis())
            .await
            .unwrap();
        let lookup = |digest| LookupKey {
            digest,
            kind: crate::response_cache::key::FetchKind::Root,
            type_name: "Query",
            scoped: false,
        };
        let found = store
            .get_many("products", &[lookup(&[5; 32]), lookup(&[6; 32])])
            .await
            .unwrap();
        assert!(matches!(&found[0], Some(Stored::Entry(entry)) if entry.meta.vary == tenant));
        assert!(matches!(&found[1], Some(Stored::Record(found)) if **found == record));
        // the record isn't indexed
        assert_eq!(store.invalidate(&[tag]).await.unwrap(), 1);
    }

    /// Needs a Redis 7 at `REDIS_URL`.
    #[tokio::test]
    #[ignore = "needs a Redis at REDIS_URL"]
    async fn cleanup_keeps_members_redis_may_still_hold() {
        let prefix = format!("cleanup-test-{}:", rand::random::<u32>());
        let store = RedisStore::connect(
            &config(serde_json::json!({ "key_prefix": prefix })),
            Default::default(),
        )
        .await
        .unwrap();
        let tag = Tag::Subgraph("products".into());
        let mut entry = entry();
        entry.meta.expires_at = now_millis() + 60_000;
        let new = NewEntry {
            digest: [9; 32],
            kind: crate::response_cache::key::FetchKind::Root,
            type_name: "Query".into(),
            scoped: false,
            tags: vec![tag.clone()],
            entry,
            record: None,
        };
        store.write("products", vec![new], 0).await.unwrap();
        // the member's expiry just passed by this router's clock, but Redis may still hold the
        // entry: its clock, or the writer's, can be a little behind
        let index = store.index_key(&tag);
        let key = store.key(
            "products",
            &LookupKey {
                digest: &[9; 32],
                kind: crate::response_cache::key::FetchKind::Root,
                type_name: "Query",
                scoped: false,
            },
        );
        let _: () = store
            .pool
            .zadd(
                index.as_str(),
                Some(fred::types::SetOptions::XX),
                None,
                false,
                false,
                vec![((now_millis() - 500) as f64, key.as_str())],
            )
            .await
            .unwrap();
        store.cleanup().await;
        // so the invalidation still finds it
        assert_eq!(store.invalidate(&[tag]).await.unwrap(), 1);
    }

    #[test]
    fn breaker_pauses_after_failures_in_a_row() {
        let breaker = Breaker::default();
        let failed: Result<(), StoreError> = Err(StoreError::Timeout);
        assert!(!breaker.record(&failed));
        assert!(!breaker.record(&failed));
        // a success in between starts the count over
        assert!(!breaker.record(&Ok(())));
        assert!(!breaker.record(&failed));
        assert!(!breaker.record(&failed));
        assert!(breaker.check().is_ok());
        // the third in a row pauses, once
        assert!(breaker.record(&failed));
        assert!(!breaker.record(&failed));
        assert!(matches!(breaker.check(), Err(StoreError::Unavailable)));
        breaker.resume();
        assert!(breaker.check().is_ok());
        assert!(!breaker.record(&failed));
    }
}
