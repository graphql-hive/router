//! The same checks against every store backend.

use std::sync::Arc;

use bytes::Bytes;
use hive_cdn_proxy::core::{Key, Record};
use hive_cdn_proxy::store::Store;
use object_store::aws::AmazonS3Builder;

fn record(etag: &str, body: &str, used_at: u64) -> Record {
    Record {
        etag: etag.into(),
        body: Bytes::from(body.to_string()),
        used_at,
    }
}

async fn check(store: &Store) {
    let a = Key::new("/artifacts/v1/a/supergraph", "key-1");
    let b = Key::new("/artifacts/v1/b/supergraph", "key-1");
    let other = Key::new("/artifacts/v1/a/supergraph", "key-2");

    assert!(store.load(&a).await.is_none(), "empty store is a miss");

    store.put(&a, &record("\"v1\"", "sdl v1", 100)).await;
    store.put(&a, &record("\"v2\"", "sdl v2", 100)).await;
    let got = store.load(&a).await.expect("stored");
    assert_eq!(
        (got.etag.as_str(), &got.body[..]),
        ("\"v2\"", &b"sdl v2"[..])
    );
    assert!(
        store.load(&other).await.is_none(),
        "keys don't share records"
    );

    // sweep keeps what was read recently and drops what wasn't
    store.put(&b, &record("\"b1\"", "sdl b", 100)).await;
    store.put(&other, &record("\"o1\"", "sdl o", 100)).await;
    store.touch(&a, 500).await;
    store.sweep(300).await;
    assert!(
        store.load(&a).await.is_some(),
        "recently read survives the sweep"
    );
    assert!(store.load(&b).await.is_none(), "unused is swept");
    assert!(store.load(&other).await.is_none(), "unused is swept");

    // a revoked key loses everything; others keep theirs
    store.put(&b, &record("\"b1\"", "sdl b", 1_000)).await;
    store.put(&other, &record("\"o1\"", "sdl o", 1_000)).await;
    store.delete_cred(&a.cred).await;
    assert!(store.load(&a).await.is_none());
    assert!(store.load(&b).await.is_none());
    assert!(store.load(&other).await.is_some(), "other keys untouched");

    store.delete(&other).await;
    assert!(store.load(&other).await.is_none());
}

#[tokio::test]
async fn filesystem() {
    let dir = tempfile::tempdir().unwrap();
    check(&Store::Fs(dir.path().to_path_buf())).await;
}

#[tokio::test]
async fn s3() {
    use s3s::auth::SimpleAuth;
    use s3s::service::S3ServiceBuilder;
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("bucket")).unwrap();
    let mut service = S3ServiceBuilder::new(s3s_fs::FileSystem::new(root.path()).unwrap());
    service.set_auth(SimpleAuth::from_single("test-access", "test-secret"));
    let service = service.build();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let app = axum::Router::new().fallback_service(axum::error_handling::HandleError::new(
            service,
            |_: s3s::HttpError| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR },
        ));
        axum::serve(listener, app).await
    });
    let s3 = AmazonS3Builder::new()
        .with_endpoint(url)
        .with_allow_http(true)
        .with_region("us-east-1")
        .with_bucket_name("bucket")
        .with_access_key_id("test-access")
        .with_secret_access_key("test-secret")
        .build()
        .unwrap();
    check(&Store::S3 {
        s3: Arc::new(s3),
        prefix: "proxy/".into(),
    })
    .await;
}
