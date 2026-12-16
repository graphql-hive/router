use std::sync::Arc;
use std::time::Duration;

use object_store::aws::AmazonS3Builder;

use hive_cdn_proxy::core::Config;
use hive_cdn_proxy::server::{serve, Settings};
use hive_cdn_proxy::store::Store;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// A duration like `10s` or `500ms`. A value that doesn't parse stops startup
/// rather than quietly falling back to the default.
fn duration(name: &str) -> Option<u64> {
    let value = env(name)?;
    match humantime::parse_duration(&value) {
        Ok(d) => Some(d.as_millis() as u64),
        Err(err) => {
            eprintln!("{name}={value:?} is not a duration (like 10s or 500ms): {err}");
            std::process::exit(1);
        }
    }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let listen = env("HIVE_CDN_PROXY_LISTEN").unwrap_or_else(|| "0.0.0.0:4100".into());
    let settings = Settings {
        upstream: env("HIVE_CDN_PROXY_UPSTREAM")
            .unwrap_or_else(|| "https://cdn.graphql-hive.com".into()),
        // shorter than the router's own CDN timeout, so a dead CDN can't outlast the router's wait
        upstream_timeout: Duration::from_secs(10),
        store: store().map(Arc::new),
        cfg: Config {
            fresh: duration("HIVE_CDN_PROXY_FRESH").unwrap_or(Config::default().fresh),
            ..Config::default()
        },
    };
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    eprintln!(
        "hive-cdn-proxy listening on {listen}, upstream {}, fresh {}ms",
        settings.upstream, settings.cfg.fresh
    );
    serve(listener, settings).await
}

/// One of: HIVE_CDN_PROXY_STORE_DIR (a local dir or a mounted volume),
/// HIVE_CDN_PROXY_S3_BUCKET (credentials and region from the usual AWS_* env vars).
/// Unset means memory only.
fn store() -> Option<Store> {
    let prefix = env("HIVE_CDN_PROXY_STORE_PREFIX").unwrap_or_else(|| "hive-cdn-proxy/".into());
    if let Some(dir) = env("HIVE_CDN_PROXY_STORE_DIR") {
        return Some(Store::Fs(dir.into()));
    }
    let bucket = env("HIVE_CDN_PROXY_S3_BUCKET")?;
    let s3 = AmazonS3Builder::from_env()
        .with_bucket_name(bucket)
        .build()
        .expect("S3 store config");
    Some(Store::S3 {
        s3: Arc::new(s3),
        prefix,
    })
}
