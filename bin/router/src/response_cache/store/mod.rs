mod memory;
// pub for the benches, which time the entry codec and key format
pub mod redis;

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use bytes::{BufMut, Bytes, BytesMut};
use http::HeaderValue;

pub use memory::MemoryStore;
pub use redis::RedisStore;

use crate::executor::headers::cache_control::{aged, aged_header, CacheControl};

use super::{key::FetchKind, tags::Tag};

/// How long an invalidation marker lasts. A write whose lookup started before a marker's time
/// is dropped.
pub const MARKER_LIFETIME_MS: u64 = 5 * 60 * 1000;
/// A write whose request started longer ago than this is skipped, so it can't outlive the
/// markers it's checked against. Leaves 30s for the write itself, which takes under 10s.
pub const MAX_WRITE_AGE_MS: u64 = MARKER_LIFETIME_MS - 30_000;
/// Allowed clock difference between routers and Redis when comparing a marker's time.
pub const MARKER_SLACK_MS: u64 = 1000;

/// What both stores hand back: metadata plus the body.
#[derive(Debug, Clone)]
pub struct CachedEntry {
    pub meta: EntryMeta,
    /// A root fetch: `{"data":…}`. An entity: the entity's JSON, as the subgraph returned it.
    pub body: Bytes,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EntryMeta {
    /// Unix millis when the subgraph response arrived.
    pub stored_at: u64,
    /// Unix millis when the entry stops being served.
    pub expires_at: u64,
    /// The `Age` header it arrived with, in seconds.
    pub age: u32,
    /// The subgraph's header, parsed once when the entry was stored.
    pub cache_control: CacheControl,
    pub from_fallback: bool,
    pub private: bool,
    /// The cache tags the entry was stored with, so a hit's CDN header matches a miss's.
    pub cache_tags: CacheTags,
}

/// Cache tags as `[length: u32 LE][bytes]` each, the layout Redis stores, so a hit takes them
/// as a slice of the entry. A tag's UTF-8 is only checked when the CDN header reads it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CacheTags(Bytes);

impl CacheTags {
    pub fn new<S: AsRef<str>>(tags: impl IntoIterator<Item = S>) -> Self {
        let mut buf = BytesMut::new();
        for tag in tags {
            let tag = tag.as_ref();
            buf.put_u32_le(tag.len() as u32);
            buf.put_slice(tag.as_bytes());
        }
        Self(buf.freeze())
    }

    /// `None` when a length runs past the end.
    pub fn from_encoded(bytes: Bytes) -> Option<Self> {
        let mut rest = &bytes[..];
        while !rest.is_empty() {
            let (len, tail) = rest.split_first_chunk::<4>()?;
            rest = tail.get(u32::from_le_bytes(*len) as usize..)?;
        }
        Some(Self(bytes))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// A tag that isn't UTF-8, only possible from damaged Redis bytes, is skipped.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        let mut rest = &self.0[..];
        std::iter::from_fn(move || loop {
            let (len, tail) = rest.split_first_chunk::<4>()?;
            let (tag, tail) = tail.split_at_checked(u32::from_le_bytes(*len) as usize)?;
            rest = tail;
            if let Ok(tag) = std::str::from_utf8(tag) {
                return Some(tag);
            }
        })
    }
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

impl CachedEntry {
    pub fn is_fresh(&self, now: u64) -> bool {
        self.meta.expires_at > now
    }

    /// The subgraph's header with `max-age` and `s-maxage` lowered by the time spent in the
    /// cache plus `Age`, so a CDN never keeps the response longer than the router does.
    pub fn client_cache_control(&self, now: u64) -> HeaderValue {
        let (elapsed, remaining) = self.elapsed_and_remaining(now);
        aged_header(
            &self.meta.cache_control,
            elapsed,
            remaining,
            self.meta.from_fallback,
            self.meta.private,
        )
    }

    /// [`Self::client_cache_control`] before it's written out, for merging several hits.
    pub fn aged_cache_control(&self, now: u64) -> CacheControl {
        let (elapsed, remaining) = self.elapsed_and_remaining(now);
        aged(
            &self.meta.cache_control,
            elapsed,
            remaining,
            self.meta.from_fallback,
            self.meta.private,
        )
    }

    /// Seconds since the response was created (time in the cache plus `Age`), and seconds
    /// left on the entry.
    fn elapsed_and_remaining(&self, now: u64) -> (u32, u32) {
        let in_cache = now.saturating_sub(self.meta.stored_at).div_ceil(1000);
        let elapsed = u32::try_from(in_cache)
            .unwrap_or(u32::MAX)
            .saturating_add(self.meta.age);
        let remaining =
            u32::try_from(self.meta.expires_at.saturating_sub(now) / 1000).unwrap_or(u32::MAX);
        (elapsed, remaining)
    }
}

/// An entry to store, with its key. Owned, because writes run on a spawned task.
pub struct NewEntry {
    /// The shared digest, or the scoped one for a private response.
    pub digest: [u8; 32],
    pub kind: FetchKind,
    /// Only Redis reads it, for the key's plain-text part.
    pub type_name: Arc<str>,
    pub scoped: bool,
    /// What the entry is indexed under, for invalidation.
    pub tags: Vec<Tag>,
    pub entry: CachedEntry,
}

/// A key to read. `kind`, `type_name` and `scoped` only matter to Redis.
pub struct LookupKey<'a> {
    pub digest: &'a [u8; 32],
    pub kind: FetchKind,
    pub type_name: &'a str,
    pub scoped: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("timed out")]
    Timeout,
    /// Paused after failures in a row, until Redis answers a ping.
    #[error("paused after repeated failures")]
    Unavailable,
    #[error(transparent)]
    Redis(#[from] fred::error::Error),
}

pub enum CacheStore {
    Memory(MemoryStore),
    Redis(RedisStore),
}

impl CacheStore {
    /// Missing and expired keys come back as `None`.
    pub async fn get_many(
        &self,
        subgraph_name: &str,
        keys: &[LookupKey<'_>],
    ) -> Result<Vec<Option<Arc<CachedEntry>>>, StoreError> {
        let entries = match self {
            CacheStore::Memory(store) => store.get_many(keys),
            CacheStore::Redis(store) => store.get_many(subgraph_name, keys).await?,
        };
        let now = now_millis();
        Ok(entries
            .into_iter()
            .map(|entry| entry.filter(|entry| entry.is_fresh(now)))
            .collect())
    }

    /// An entry is dropped when one of its tags was invalidated after `lookup_started`
    /// (unix millis), so an overlapping invalidation leaves at worst a miss.
    pub async fn write(
        &self,
        subgraph_name: &str,
        entries: Vec<NewEntry>,
        lookup_started: u64,
    ) -> Result<(), StoreError> {
        match self {
            CacheStore::Memory(store) => {
                store.write(entries, lookup_started);
                Ok(())
            }
            CacheStore::Redis(store) => store.write(subgraph_name, entries, lookup_started).await,
        }
    }

    /// Removes every entry indexed under `tags`, and leaves a marker on each tag. Returns how
    /// many keys it removed.
    pub async fn invalidate(&self, tags: &[Tag]) -> Result<u64, StoreError> {
        match self {
            CacheStore::Memory(store) => Ok(store.invalidate(tags)),
            CacheStore::Redis(store) => store.invalidate(tags).await,
        }
    }

    /// Background upkeep of the tag indexes, every minute, until the store is dropped.
    pub fn spawn_cleanup(self: &Arc<Self>) {
        let store = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            interval.tick().await;
            loop {
                interval.tick().await;
                let Some(store) = store.upgrade() else {
                    return;
                };
                match &*store {
                    CacheStore::Memory(store) => store.sweep(),
                    CacheStore::Redis(store) => store.cleanup().await,
                }
            }
        });
    }

    pub fn backend(&self) -> &'static str {
        match self {
            CacheStore::Memory(_) => "memory",
            CacheStore::Redis(_) => "redis",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_header_is_aged() {
        let entry = CachedEntry {
            meta: EntryMeta {
                stored_at: 10_000,
                expires_at: 70_000,
                age: 5,
                cache_control: CacheControl {
                    is_public: true,
                    max_age: Some(65),
                    ..Default::default()
                },
                from_fallback: false,
                private: false,
                cache_tags: CacheTags::default(),
            },
            body: Bytes::new(),
        };
        // 20s in the cache plus the 5s it arrived with
        assert_eq!(entry.client_cache_control(30_000), "public, max-age=40");

        let mut fallback = entry.clone();
        fallback.meta.from_fallback = true;
        fallback.meta.private = true;
        fallback.meta.cache_control.max_age = None;
        assert_eq!(fallback.client_cache_control(30_000), "private, max-age=40");
    }
}
