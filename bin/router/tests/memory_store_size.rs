//! The memory store's real heap, counted by the allocator, against its max_size. Its own
//! test binary, so the counting allocator sees nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use hive_router::executor::headers::cache_control::CacheControl;
use hive_router::response_cache::key::FetchKind;
use hive_router::response_cache::store::{
    now_millis, CacheTags, CachedEntry, EntryMeta, LookupKey, MemoryStore, NewEntry,
};
use hive_router::response_cache::tags::Tag;
use hive_router::sonic_rs;

struct Counting;
static LIVE: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.fetch_add(l.size() as isize, Ordering::Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size() as isize, Ordering::Relaxed);
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        LIVE.fetch_add(n as isize - l.size() as isize, Ordering::Relaxed);
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static A: Counting = Counting;

fn live() -> isize {
    LIVE.load(Ordering::Relaxed)
}

fn body(i: usize, pad: usize) -> Bytes {
    let json = format!(
        r#"{{"__typename":"Product","upc":"{i}","name":"{}","price":{i}}}"#,
        "x".repeat(pad)
    );
    let value: sonic_rs::Value = sonic_rs::from_str(&json).unwrap();
    // same as a write: an owned Vec from to_vec, capacity and all
    Bytes::from(sonic_rs::to_vec(&value).unwrap())
}

fn digest(i: usize) -> [u8; 32] {
    *blake3::hash(&i.to_le_bytes()).as_bytes()
}

fn new_entry(i: usize, pad: usize, tagged: bool) -> NewEntry {
    let subgraph: Arc<str> = Arc::from("products");
    let tags = if tagged {
        vec![
            Tag::Type {
                subgraph: subgraph.clone(),
                type_name: Arc::from("Product"),
            },
            Tag::Subgraph(subgraph),
            Tag::entity("Product", &sonic_rs::json!({ "upc": i.to_string() })),
        ]
    } else {
        vec![]
    };
    let stored_at = now_millis();
    NewEntry {
        digest: digest(i),
        kind: FetchKind::Entity,
        type_name: Arc::from("Product"),
        scoped: false,
        tags,
        entry: CachedEntry {
            meta: EntryMeta {
                stored_at,
                expires_at: stored_at + 3_600_000,
                age: 0,
                cache_control: CacheControl {
                    is_public: true,
                    max_age: Some(3600),
                    ..Default::default()
                },
                from_fallback: false,
                private: false,
                cache_tags: CacheTags::default(),
            },
            body: body(i, pad),
        },
    }
}

/// Fills a store with `n` entries, one write each, then sweeps it like the minute timer does,
/// and returns (heap held, body bytes).
fn fill(max_size: u64, n: usize, pad: usize, tagged: bool) -> (isize, usize) {
    let before = live();
    let store = MemoryStore::new(max_size, Default::default());
    let mut body_len = 0;
    for i in 0..n {
        let entry = new_entry(i, pad, tagged);
        body_len += entry.entry.body.len();
        store.write(vec![entry], now_millis());
    }
    // moka applies evictions lazily; reads give it a chance to catch up
    for i in 0..n.min(10_000) {
        let d = digest(i);
        let _ = store.get_many(&[LookupKey {
            digest: &d,
            kind: FetchKind::Entity,
            type_name: "Product",
            scoped: false,
        }]);
    }
    store.sweep();
    let held = live() - before;
    drop(store);
    (held, body_len)
}

#[test]
fn memory_store_heap_stays_near_max_size() {
    const MAX: u64 = 4 * 1024 * 1024;
    for (pad, tagged) in [(0, false), (1000, false), (100, true), (1000, true)] {
        let (held, _) = fill(MAX, 40_000, pad, tagged);
        let ratio = held as f64 / MAX as f64;
        assert!(
            ratio < 1.15,
            "pad {pad}, tags {tagged}: the store holds {ratio:.2}x its max_size"
        );
    }
}
