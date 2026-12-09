//! The response cache's per-request work, outside Redis and the network: building keys,
//! the Redis key text and entry codec, the memory store lookup, turning hits back into
//! subgraph responses, and the entity tags a write computes.

use std::hint::black_box;
use std::sync::Arc;

use bytes::Bytes;
use criterion::{criterion_group, criterion_main, Criterion};
use hive_router::executor::headers::cache_control::CacheControl;
use hive_router::http::{HeaderMap, HeaderName, HeaderValue};
use hive_router::query_planner::state::entity_keys::{KeyField, KeyShapesByType};
use hive_router::response_cache::key::{FetchKind, KeyBuilder, ScopeId};
use hive_router::response_cache::store::redis::{decode, encode, entry_key, EntryState};
use hive_router::response_cache::store::{
    now_millis, CacheTags, CachedEntry, EntryMeta, LookupKey, MemoryStore, NewEntry,
};
use hive_router::response_cache::tags::representation_entity_tags;
use hive_router::response_cache::{entity_hits_response, root_hit_response, HitLabels};
use hive_router::{configure_global_allocator, sonic_rs, RouterGlobalAllocator};

// the router's allocator, so allocations cost what they do in production
configure_global_allocator!();

/// Entities per fetch, a mid-sized `_entities` batch.
const ENTITIES: usize = 100;

fn representations() -> (Vec<u8>, Vec<std::ops::Range<usize>>) {
    let mut buf = Vec::new();
    let mut spans = Vec::with_capacity(ENTITIES);
    for i in 0..ENTITIES {
        let start = buf.len();
        buf.extend_from_slice(format!(r#"{{"__typename":"Product","upc":"{i}"}}"#).as_bytes());
        spans.push(start..buf.len());
    }
    (buf, spans)
}

fn entity_body(i: usize) -> Bytes {
    Bytes::from(format!(
        r#"{{"__typename":"Product","upc":"{i}","name":"Product {i}","price":{},"weight":{},"inStock":true,"shippingEstimate":50,"reviews":[{{"id":"{i}-1","body":"Great table, sturdy and easy to put together."}}]}}"#,
        899 + i,
        100 + i
    ))
}

fn entry(body: Bytes) -> CachedEntry {
    let stored_at = now_millis();
    CachedEntry {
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
            cache_tags: CacheTags::new(["products"]),
        },
        body,
    }
}

const ENTITY_OPERATION: &str = "query($representations:[_Any!]!){_entities(representations:$representations){...on Product{name price weight inStock shippingEstimate reviews{id body}}}}";

/// The plan keeps the operation's digest, so a request doesn't hash the text.
fn key_builder(
    operation: &[u8; 32],
    headers: &HeaderMap,
    key_headers: &[HeaderName],
) -> KeyBuilder {
    KeyBuilder::new(
        "products",
        "http://products",
        &[7; 32],
        operation,
        &[("first", Some(b"5".as_slice())), ("locale", None)],
        headers,
        key_headers,
        None,
        ScopeId::new("user-42"),
    )
}

fn keys(c: &mut Criterion) {
    let mut headers = HeaderMap::new();
    headers.insert("x-tenant", HeaderValue::from_static("acme"));
    let key_headers = [HeaderName::from_static("x-tenant")];
    let (buf, spans) = representations();
    let operation =
        hive_router::query_planner::planner::plan_nodes::OperationDigest::of(ENTITY_OPERATION).0;

    c.bench_function("response_cache/keys/root", |b| {
        b.iter(|| black_box(key_builder(&operation, &headers, &key_headers).root("Query")))
    });
    c.bench_function("response_cache/keys/entities_100", |b| {
        b.iter(|| {
            let builder = key_builder(&operation, &headers, &key_headers);
            let pairs: Vec<_> = spans
                .iter()
                .map(|span| builder.entity(&buf[span.clone()]))
                .collect();
            black_box(pairs)
        })
    });
}

fn redis(c: &mut Criterion) {
    let digests: Vec<[u8; 32]> = (0..ENTITIES as u8).map(|i| [i; 32]).collect();
    let lookups: Vec<LookupKey> = digests
        .iter()
        .map(|digest| LookupKey {
            digest,
            kind: FetchKind::Entity,
            type_name: "Product",
            scoped: false,
        })
        .collect();
    let entries: Vec<CachedEntry> = (0..ENTITIES).map(|i| entry(entity_body(i))).collect();
    let encoded: Vec<Bytes> = entries
        .iter()
        .map(|entry| encode(EntryState::Confirmed, 1, entry))
        .collect();

    c.bench_function("response_cache/redis/entry_key_100", |b| {
        b.iter(|| {
            let keys: Vec<String> = lookups
                .iter()
                .map(|key| entry_key("hive:rc:", false, "products", key))
                .collect();
            black_box(keys)
        })
    });
    c.bench_function("response_cache/redis/encode_100", |b| {
        b.iter(|| {
            let bytes: Vec<Bytes> = entries
                .iter()
                .map(|entry| encode(EntryState::Confirmed, 1, entry))
                .collect();
            black_box(bytes)
        })
    });
    c.bench_function("response_cache/redis/decode_100", |b| {
        b.iter(|| {
            let decoded: Vec<_> = encoded.iter().map(|bytes| decode(bytes.clone())).collect();
            black_box(decoded)
        })
    });
}

fn memory(c: &mut Criterion) {
    let store = MemoryStore::new(64 * 1024 * 1024, Default::default());
    let digests: Vec<[u8; 32]> = (0..ENTITIES as u8).map(|i| [i; 32]).collect();
    store.write(
        digests
            .iter()
            .enumerate()
            .map(|(i, digest)| NewEntry {
                digest: *digest,
                kind: FetchKind::Entity,
                type_name: Arc::from("Product"),
                scoped: false,
                tags: vec![],
                entry: entry(entity_body(i)),
            })
            .collect(),
        now_millis(),
    );
    let lookups: Vec<LookupKey> = digests
        .iter()
        .map(|digest| LookupKey {
            digest,
            kind: FetchKind::Entity,
            type_name: "Product",
            scoped: false,
        })
        .collect();
    assert!(store.get_many(&lookups).iter().all(Option::is_some));

    c.bench_function("response_cache/memory/get_many_100", |b| {
        b.iter(|| black_box(store.get_many(black_box(&lookups))))
    });
}

fn hits(c: &mut Criterion) {
    let products: Vec<String> = (0..5)
        .map(|i| String::from_utf8(entity_body(i).to_vec()).unwrap())
        .collect();
    let root = entry(Bytes::from(format!(
        r#"{{"data":{{"topProducts":[{}]}}}}"#,
        products.join(",")
    )));
    let entities: Vec<CachedEntry> = (0..ENTITIES).map(|i| entry(entity_body(i))).collect();
    let refs: Vec<&CachedEntry> = entities.iter().collect();
    let mut headers = HeaderMap::new();
    headers.insert("x-tenant", HeaderValue::from_static("acme"));
    let (buf, spans) = representations();
    let operation =
        hive_router::query_planner::planner::plan_nodes::OperationDigest::of(ENTITY_OPERATION).0;
    let builder = key_builder(&operation, &headers, &[]);
    let pairs: Vec<_> = spans
        .iter()
        .filter_map(|span| builder.entity(&buf[span.clone()]))
        .collect();

    c.bench_function("response_cache/hit/root", |b| {
        b.iter(|| black_box(root_hit_response(black_box(&root), None)))
    });
    c.bench_function("response_cache/hit/entities_100", |b| {
        b.iter(|| {
            black_box(entity_hits_response(
                black_box(&[("_entities", refs.as_slice())]),
                None,
            ))
        })
    });
    c.bench_function("response_cache/hit/labels_100", |b| {
        b.iter(|| black_box(HitLabels::new(&pairs, refs.iter().copied())))
    });
}

fn writes(c: &mut Criterion) {
    let keys: KeyShapesByType = [(
        "Product".to_string(),
        vec![
            vec![KeyField {
                name: "upc".to_string(),
                fields: None,
            }],
            vec![
                KeyField {
                    name: "sku".to_string(),
                    fields: Some(vec![KeyField {
                        name: "id".to_string(),
                        fields: None,
                    }]),
                },
                KeyField {
                    name: "upc".to_string(),
                    fields: None,
                },
            ],
        ],
    )]
    .into_iter()
    .collect();
    let raw: Vec<String> = (0..ENTITIES)
        .map(|i| {
            format!(
                r#"{{"__typename":"Product","upc":"{i}","sku":{{"id":"sku-{i}","region":"eu"}}}}"#
            )
        })
        .collect();
    let representations: Vec<sonic_rs::Value> = raw
        .iter()
        .map(|rep| sonic_rs::from_str(rep).unwrap())
        .collect();

    c.bench_function("response_cache/write/entity_tags_100", |b| {
        b.iter(|| {
            let tags: Vec<_> = representations
                .iter()
                .map(|rep| representation_entity_tags("Product", rep, Some(&keys)))
                .collect();
            black_box(tags)
        })
    });
    // what a miss does per entity: parse the representation, then tag it
    c.bench_function("response_cache/write/entity_tags_from_bytes_100", |b| {
        b.iter(|| {
            let tags: Vec<_> = raw
                .iter()
                .map(|rep| {
                    let rep: sonic_rs::Value = sonic_rs::from_str(rep).unwrap();
                    representation_entity_tags("Product", &rep, Some(&keys))
                })
                .collect();
            black_box(tags)
        })
    });
}

criterion_group!(benches, keys, redis, memory, hits, writes);
criterion_main!(benches);
