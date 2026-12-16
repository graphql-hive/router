//! The persistent tier: a directory (local disk or a mounted Kubernetes
//! PersistentVolume) or S3.
//!
//! Same rules for all three:
//! - a record is the body plus a small header (format version, the CDN's ETag);
//!   a format we don't know reads as a miss
//! - the last-read time lives apart from the record, so a "still in use" write
//!   can never put an older body back over a newer one
//! - nothing here expires on its own: no TTLs, no lifecycle rules. The core
//!   decides what goes, and never during a CDN outage
//! - every failure is swallowed: a failed read is a miss, a failed write leaves
//!   the old record, and the core is fine with both

use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use futures::StreamExt;
use object_store::aws::AmazonS3;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};
use sha2::{Digest, Sha256};

use crate::core::{Key, Millis, Record};

pub enum Store {
    Fs(PathBuf),
    S3 { s3: Arc<AmazonS3>, prefix: String },
}

const FORMAT: u32 = 1;

#[derive(serde::Serialize, serde::Deserialize)]
struct Header {
    v: u32,
    etag: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `<cred>/<sha256(path)>`: no request path ever becomes a file or object name.
fn name(key: &Key) -> String {
    format!("{}/{}", key.cred, hex(&Sha256::digest(key.path.as_bytes())))
}

fn encode(record: &Record) -> Option<Vec<u8>> {
    let header = serde_json::to_string(&Header {
        v: FORMAT,
        etag: record.etag.clone(),
    })
    .ok()?;
    let mut data = header.into_bytes();
    data.push(b'\n');
    data.extend_from_slice(&record.body);
    Some(data)
}

fn decode(data: &[u8]) -> Option<Record> {
    let split = data.iter().position(|b| *b == b'\n')?;
    let header: Header = serde_json::from_slice(&data[..split]).ok()?;
    if header.v != FORMAT {
        return None;
    }
    Some(Record {
        etag: header.etag,
        body: Bytes::copy_from_slice(&data[split + 1..]),
        // only the sweep reads this, and it reads it from the separate file
        used_at: 0,
    })
}

impl Store {
    pub async fn load(&self, key: &Key) -> Option<Record> {
        match self {
            Store::Fs(dir) => decode(&tokio::fs::read(dir.join(name(key))).await.ok()?),
            Store::S3 { s3, prefix } => {
                let got = s3
                    .get(&ObjectPath::from(format!("{prefix}{}", name(key))))
                    .await
                    .ok()?;
                decode(&got.bytes().await.ok()?)
            }
        }
    }

    pub async fn put(&self, key: &Key, record: &Record) {
        let Some(data) = encode(record) else {
            return;
        };
        match self {
            Store::Fs(dir) => write_atomic(&dir.join(name(key)), &data).await,
            Store::S3 { s3, prefix } => {
                // a single PUT is atomic: readers see the old object or the new one
                let path = ObjectPath::from(format!("{prefix}{}", name(key)));
                let _ = s3.put(&path, PutPayload::from(data)).await;
            }
        }
        self.touch(key, record.used_at).await;
    }

    /// Records the last-read time next to the record.
    pub async fn touch(&self, key: &Key, used_at: Millis) {
        let value = used_at.to_string();
        match self {
            // ponytail: read-then-write can lose a bump between replicas; harmless with a day-long touch period and a 30-day sweep
            Store::Fs(dir) => {
                let path = dir.join(format!("{}.used", name(key)));
                let newer = read_number(&path).await.is_none_or(|old| old < used_at);
                if newer {
                    write_atomic(&path, value.as_bytes()).await;
                }
            }
            Store::S3 { s3, prefix } => {
                let path = ObjectPath::from(format!("{prefix}{}.used", name(key)));
                let _ = s3.put(&path, PutPayload::from(value.into_bytes())).await;
            }
        }
    }

    pub async fn delete(&self, key: &Key) {
        let record = name(key);
        let used = format!("{record}.used");
        match self {
            Store::Fs(dir) => {
                let _ = tokio::fs::remove_file(dir.join(&record)).await;
                let _ = tokio::fs::remove_file(dir.join(&used)).await;
            }
            Store::S3 { s3, prefix } => {
                let _ = s3
                    .delete(&ObjectPath::from(format!("{prefix}{record}")))
                    .await;
                let _ = s3
                    .delete(&ObjectPath::from(format!("{prefix}{used}")))
                    .await;
            }
        }
    }

    /// Everything stored under a revoked key.
    pub async fn delete_cred(&self, cred: &str) {
        match self {
            Store::Fs(dir) => {
                let _ = tokio::fs::remove_dir_all(dir.join(cred)).await;
            }
            Store::S3 { s3, prefix } => {
                let listed: Vec<_> = s3
                    .list(Some(&ObjectPath::from(format!("{prefix}{cred}"))))
                    .collect()
                    .await;
                for meta in listed.into_iter().flatten() {
                    let _ = s3.delete(&meta.location).await;
                }
            }
        }
    }

    /// Deletes records not read since `unused_before`. Only ever called while the
    /// CDN is answering, so whatever goes can be fetched again.
    pub async fn sweep(&self, unused_before: Millis) {
        match self {
            Store::Fs(dir) => {
                let Ok(mut creds) = tokio::fs::read_dir(dir).await else {
                    return;
                };
                while let Ok(Some(cred)) = creds.next_entry().await {
                    let Ok(mut files) = tokio::fs::read_dir(cred.path()).await else {
                        continue;
                    };
                    while let Ok(Some(file)) = files.next_entry().await {
                        let path = file.path();
                        if path.extension().is_some() {
                            continue; // .used and temp files go with their record
                        }
                        let used = path.with_extension("used");
                        if read_number(&used).await.unwrap_or(0) < unused_before {
                            let _ = tokio::fs::remove_file(&path).await;
                            let _ = tokio::fs::remove_file(&used).await;
                        }
                    }
                }
            }
            Store::S3 { s3, prefix } => {
                let root =
                    (!prefix.is_empty()).then(|| ObjectPath::from(prefix.trim_end_matches('/')));
                let listed: Vec<_> = s3.list(root.as_ref()).collect().await;
                for meta in listed.into_iter().flatten() {
                    let Some(record) = meta.location.as_ref().strip_suffix(".used") else {
                        continue;
                    };
                    let Some(used_at) = read_s3_number(s3, &meta.location).await else {
                        continue;
                    };
                    if used_at < unused_before {
                        let _ = s3.delete(&ObjectPath::from(record)).await;
                        let _ = s3.delete(&meta.location).await;
                    }
                }
            }
        }
    }
}

async fn read_number(path: &Path) -> Option<Millis> {
    tokio::fs::read_to_string(path)
        .await
        .ok()?
        .trim()
        .parse()
        .ok()
}

async fn read_s3_number(s3: &AmazonS3, path: &ObjectPath) -> Option<Millis> {
    let bytes = s3.get(path).await.ok()?.bytes().await.ok()?;
    std::str::from_utf8(&bytes).ok()?.trim().parse().ok()
}

/// Write to a temp file, then rename, so a reader never sees half a file.
async fn write_atomic(path: &Path, data: &[u8]) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let Some(parent) = path.parent() else {
        return;
    };
    let _ = tokio::fs::create_dir_all(parent).await;
    let suffix = (std::process::id() as u64) << 32 | N.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp{suffix}"));
    if tokio::fs::write(&tmp, data).await.is_ok() && tokio::fs::rename(&tmp, path).await.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
}
