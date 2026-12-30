use std::{
    hash::{BuildHasher, Hasher},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ahash::{HashMap, HashSet};
use bytes::Bytes;
use moka::{notification::RemovalCause, sync::Cache, Expiry};

use crate::{
    response_cache::{key::VaryNames, tags::Tag},
    telemetry::metrics::response_cache_metrics::ResponseCacheMetrics,
};

use super::{
    now_millis, CachedEntry, LookupKey, NewEntry, Stored, VaryRecord, MARKER_LIFETIME_MS,
    MARKER_SLACK_MS,
};

/// What an entry costs besides its body: the `Arc`, `CachedEntry` with its metadata, and
/// moka's own bookkeeping. Measured with a counting allocator, so `max_size` tracks the heap.
const ENTRY_OVERHEAD: usize = 450;

/// What each of an entry's tags costs in the tag index: its place in the tag's digest set,
/// and the tag and set themselves when it's the only member (entity tags mostly are).
const TAG_OVERHEAD: usize = 150;

/// Keyed by the digest alone, sized in bytes, with each entry's own expiry. The tag index and
/// invalidation markers sit under one lock with the writes, so an invalidation and a write
/// never interleave.
pub struct MemoryStore {
    entries: Cache<[u8; 32], Weighed, DigestHasher>,
    index: Mutex<TagIndex>,
}

/// An entry or record with its weight, worked out on write, when its tags are known.
#[derive(Clone)]
struct Weighed {
    stored: Stored,
    weight: u32,
}

/// The bytes of the names in `sets`.
fn names_len<'a>(sets: impl IntoIterator<Item = &'a VaryNames>) -> usize {
    sets.into_iter()
        .flat_map(VaryNames::iter)
        .map(|name| name.as_str().len())
        .sum()
}

impl Weighed {
    fn entry(mut entry: CachedEntry, tags: usize) -> Self {
        // bodies come with spare capacity from their writers, and a cached one lives for
        // its whole ttl, so it's copied to an exact-size buffer the weight matches
        entry.body = Bytes::copy_from_slice(&entry.body);
        let weight = entry.body.len()
            + entry.meta.cache_tags.as_bytes().len()
            + names_len([&entry.meta.vary])
            + ENTRY_OVERHEAD
            + tags * TAG_OVERHEAD;
        Self {
            stored: Stored::Entry(Arc::new(entry)),
            weight: u32::try_from(weight).unwrap_or(u32::MAX),
        }
    }

    /// A record weighs like an entry whose body is its names.
    fn record(record: VaryRecord) -> Self {
        let weight = names_len(&record.sets) + ENTRY_OVERHEAD;
        Self {
            stored: Stored::Record(Arc::new(record)),
            weight: u32::try_from(weight).unwrap_or(u32::MAX),
        }
    }
}

#[derive(Default)]
struct TagIndex {
    /// The digests written under each tag. Evicted entries stay until the next sweep.
    // ponytail: between sweeps the index can run over max_size by a minute of writes' tags.
    // Drop members from moka's eviction listener if that shows up (mind the index lock).
    members: HashMap<Tag, HashSet<[u8; 32]>>,
    /// When each tag was last invalidated, in unix millis. Kept for `MARKER_LIFETIME_MS`.
    markers: HashMap<Tag, u64>,
}

impl MemoryStore {
    pub fn new(max_size: u64, metrics: ResponseCacheMetrics) -> Self {
        let evictions = metrics.clone();
        let entries = Cache::builder()
            .max_capacity(max_size)
            .weigher(|_key: &[u8; 32], weighed: &Weighed| weighed.weight)
            .expire_after(EntryExpiry)
            // only `Size` means the store was full. expired, invalidated and replaced
            // entries are normal
            .eviction_listener(move |_key, _stored, cause| {
                if cause == RemovalCause::Size {
                    evictions.record_memory_eviction();
                }
            })
            .build_with_hasher(DigestHasher);
        let size = entries.clone();
        metrics.observe_memory_size(move || size.weighted_size());
        Self {
            entries,
            index: Mutex::new(TagIndex::default()),
        }
    }

    pub fn get_many(&self, keys: &[LookupKey<'_>]) -> Vec<Option<Stored>> {
        keys.iter()
            .map(|key| self.entries.get(key.digest).map(|weighed| weighed.stored))
            .collect()
    }

    /// Drops an entry, and its record, when one of its tags was invalidated after
    /// `lookup_started`.
    pub fn write(&self, entries: Vec<NewEntry>, lookup_started: u64) {
        if entries.iter().all(|entry| entry.tags.is_empty()) {
            for new in entries {
                self.insert(new, 0);
            }
            return;
        }
        let mut index = self.index.lock().expect("tag index lock");
        for mut new in entries {
            let invalidated = new.tags.iter().any(|tag| {
                index
                    .markers
                    .get(tag)
                    .is_some_and(|at| at + MARKER_SLACK_MS > lookup_started)
            });
            if invalidated {
                continue;
            }
            let tags = std::mem::take(&mut new.tags);
            let count = tags.len();
            for tag in tags {
                index.members.entry(tag).or_default().insert(new.digest);
            }
            self.insert(new, count);
        }
    }

    fn insert(&self, new: NewEntry, tags: usize) {
        if let Some((digest, record)) = new.record {
            self.entries.insert(digest, Weighed::record(record));
        }
        self.entries
            .insert(new.digest, Weighed::entry(new.entry, tags));
    }

    /// Removes every entry indexed under `tags` and returns how many it removed.
    pub fn invalidate(&self, tags: &[Tag]) -> u64 {
        let now = now_millis();
        let mut index = self.index.lock().expect("tag index lock");
        index.markers.retain(|_, at| *at + MARKER_LIFETIME_MS > now);
        let mut removed = 0;
        for tag in tags {
            index.markers.insert(tag.clone(), now);
            for digest in index.members.remove(tag).into_iter().flatten() {
                if self.entries.remove(&digest).is_some() {
                    removed += 1;
                }
            }
        }
        removed
    }

    /// Drops index members whose entry expired or was evicted, and old markers.
    pub fn sweep(&self) {
        let mut index = self.index.lock().expect("tag index lock");
        index.members.retain(|_, digests| {
            digests.retain(|digest| self.entries.contains_key(digest));
            // a set grows with every write between sweeps, and keeps that capacity after the
            // evicted members are gone, so give it back once it's mostly empty
            if digests.capacity() > digests.len() * 2 {
                digests.shrink_to_fit();
            }
            !digests.is_empty()
        });
        if index.members.capacity() > index.members.len() * 2 {
            index.members.shrink_to_fit();
        }
        let now = now_millis();
        index.markers.retain(|_, at| *at + MARKER_LIFETIME_MS > now);
    }
}

struct EntryExpiry;

impl Expiry<[u8; 32], Weighed> for EntryExpiry {
    fn expire_after_create(
        &self,
        _key: &[u8; 32],
        weighed: &Weighed,
        _created_at: Instant,
    ) -> Option<Duration> {
        Some(Duration::from_millis(
            weighed.stored.expires_at().saturating_sub(now_millis()),
        ))
    }

    fn expire_after_update(
        &self,
        key: &[u8; 32],
        weighed: &Weighed,
        updated_at: Instant,
        _duration_until_expiry: Option<Duration>,
    ) -> Option<Duration> {
        self.expire_after_create(key, weighed, updated_at)
    }
}

/// The digest is already uniform, so its first 8 bytes are the hash.
#[derive(Clone, Default)]
pub struct DigestHasher;

impl BuildHasher for DigestHasher {
    type Hasher = DigestHasherState;

    fn build_hasher(&self) -> Self::Hasher {
        DigestHasherState(0)
    }
}

pub struct DigestHasherState(u64);

impl Hasher for DigestHasherState {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        // `[u8; 32]` hashes as its length, then its bytes. Keep the first 8 bytes of the digest.
        if bytes.len() >= 8 {
            self.0 = u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"));
        }
    }

    fn write_usize(&mut self, _len: usize) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        executor::headers::cache_control::CacheControl,
        response_cache::{key::FetchKind, store::EntryMeta},
    };
    use bytes::Bytes;

    fn entry(expires_in: u64) -> CachedEntry {
        let now = now_millis();
        CachedEntry {
            meta: EntryMeta {
                stored_at: now,
                expires_at: now + expires_in,
                age: 0,
                cache_control: CacheControl::default(),
                from_fallback: false,
                private: false,
                cache_tags: Default::default(),
                vary: Default::default(),
            },
            body: Bytes::from_static(b"{}"),
        }
    }

    fn new(digest: u8, expires_in: u64, tags: Vec<Tag>) -> NewEntry {
        NewEntry {
            digest: [digest; 32],
            kind: FetchKind::Root,
            type_name: "Query".into(),
            scoped: false,
            tags,
            entry: entry(expires_in),
            record: None,
        }
    }

    fn found(store: &MemoryStore, digests: &[u8]) -> Vec<bool> {
        let keys: Vec<[u8; 32]> = digests.iter().map(|d| [*d; 32]).collect();
        let lookup: Vec<LookupKey> = keys
            .iter()
            .map(|digest| LookupKey {
                digest,
                kind: FetchKind::Root,
                type_name: "Query",
                scoped: false,
            })
            .collect();
        store
            .get_many(&lookup)
            .iter()
            .map(Option::is_some)
            .collect()
    }

    #[test]
    fn stores_and_expires_entries() {
        let store = MemoryStore::new(1024 * 1024, Default::default());
        store.write(vec![new(1, 60_000, vec![]), new(2, 1, vec![])], 0);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(found(&store, &[1, 2, 3]), vec![true, false, false]);
    }

    #[test]
    fn invalidation_removes_tagged_entries_and_blocks_older_writes() {
        let store = MemoryStore::new(1024 * 1024, Default::default());
        let products = Tag::Subgraph("products".into());
        let reviews = Tag::Subgraph("reviews".into());
        let started = now_millis();
        store.write(
            vec![
                new(1, 60_000, vec![products.clone()]),
                new(2, 60_000, vec![reviews.clone()]),
            ],
            started,
        );
        assert_eq!(store.invalidate(std::slice::from_ref(&products)), 1);
        assert_eq!(found(&store, &[1, 2]), vec![false, true]);
        // a write whose lookup started before the invalidation is dropped
        store.write(vec![new(1, 60_000, vec![products.clone()])], started);
        assert_eq!(found(&store, &[1]), vec![false]);
        // one that started well after it is stored
        store.write(
            vec![new(1, 60_000, vec![products.clone()])],
            now_millis() + MARKER_SLACK_MS,
        );
        assert_eq!(found(&store, &[1]), vec![true]);
        store.sweep();
        assert_eq!(store.invalidate(&[reviews]), 1);
    }

    /// A variant comes with its record, which isn't indexed: an invalidation removes the
    /// variant and leaves the record, and a dropped write drops both.
    #[test]
    fn variants_are_written_with_their_record() {
        let store = MemoryStore::new(1024 * 1024, Default::default());
        let products = Tag::Subgraph("products".into());
        let tenant = VaryNames::new([http::HeaderName::from_static("x-tenant")]);
        let variant = |digest: u8| {
            let mut new = new(digest, 60_000, vec![products.clone()]);
            new.entry.meta.vary = tenant.clone();
            new.record = Some((
                [9; 32],
                VaryRecord::merged(tenant.clone(), new.entry.meta.expires_at, None),
            ));
            new
        };
        let started = now_millis();
        store.write(vec![variant(1)], started);
        let lookup = |digest: &[u8; 32]| {
            store.get_many(&[LookupKey {
                digest,
                kind: FetchKind::Root,
                type_name: "Query",
                scoped: false,
            }])[0]
                .clone()
        };
        match lookup(&[9; 32]) {
            Some(Stored::Record(record)) => assert_eq!(record.sets, vec![tenant.clone()]),
            _ => panic!("no record"),
        }
        match lookup(&[1; 32]) {
            Some(Stored::Entry(entry)) => assert_eq!(entry.meta.vary, tenant),
            _ => panic!("no variant"),
        }

        assert_eq!(store.invalidate(std::slice::from_ref(&products)), 1);
        assert!(lookup(&[1; 32]).is_none());
        assert!(lookup(&[9; 32]).is_some());
        store.entries.invalidate(&[9; 32]);
        store.write(vec![variant(1)], started);
        assert!(lookup(&[9; 32]).is_none());
    }

    #[test]
    fn a_full_store_reports_its_size_and_evictions() {
        use crate::telemetry::metrics::catalog::names;
        use opentelemetry::metrics::MeterProvider;
        use opentelemetry_sdk::metrics::{
            data::{AggregatedMetrics, MetricData},
            InMemoryMetricExporter, PeriodicReader, SdkMeterProvider,
        };

        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = ResponseCacheMetrics::new(Some(&provider.meter("test")));
        // room for about 22 entries of 452 bytes
        let max_size = 10_000;
        let store = MemoryStore::new(max_size, metrics);
        let read = || {
            store.entries.run_pending_tasks();
            exporter.reset();
            provider.force_flush().unwrap();
            let exported = exporter.get_finished_metrics().unwrap();
            let metrics: Vec<_> = exported
                .last()
                .unwrap()
                .scope_metrics()
                .flat_map(|scope| scope.metrics())
                .collect();
            let size = metrics
                .iter()
                .find(|metric| metric.name() == names::RESPONSE_CACHE_MEMORY_SIZE)
                .map(|metric| match metric.data() {
                    AggregatedMetrics::U64(MetricData::Gauge(gauge)) => {
                        gauge.data_points().map(|point| point.value()).sum::<u64>()
                    }
                    _ => panic!("the size must be a u64 gauge"),
                })
                .unwrap();
            let evictions = metrics
                .iter()
                .find(|metric| metric.name() == names::RESPONSE_CACHE_MEMORY_EVICTIONS_TOTAL)
                .map_or(0, |metric| match metric.data() {
                    AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                        sum.data_points().map(|point| point.value()).sum::<u64>()
                    }
                    _ => panic!("evictions must be a u64 sum"),
                });
            (size, evictions)
        };

        // expiring isn't evicting. moka drops expired entries on a timer of about a second,
        // so the size can still count it
        store.write(vec![new(0, 1, vec![])], 0);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(read().1, 0);

        store.write((1..=100).map(|d| new(d, 60_000, vec![])).collect(), 0);
        let (size, evictions) = read();
        assert!(size > 0 && size <= max_size, "size {size}");
        assert!(evictions >= 70, "evictions {evictions}");
    }
}
