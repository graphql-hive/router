//! The persistent tier, on `object_store`: a local directory (which can be a
//! mounted Kubernetes PersistentVolume) or S3, with the same code for both.
//!
//! Per key there are two objects:
//! - `<prefix><cred>/<sha256(path)>`: the record, a one-line JSON header (format
//!   version, the CDN's ETag) and then the body
//! - the same name plus `.used`: an empty marker, rewritten when the record is
//!   read. Its modified time, which the store sets itself, says when the record
//!   was last read. So replicas marking it at the same time can't lose an
//!   update, and marking can never put an older body back.
//!
//! A record is never replaced by an older version (by the CDN's publish date):
//! on S3 the write is conditional on what was read, so replicas writing at the
//! same moment can't put an older copy back.
//!
//! Nothing expires on its own: no TTLs, no lifecycle rules. The core decides what
//! goes, and never during a CDN outage. Failures are swallowed: a failed read is
//! a miss, a failed write leaves the old record, and the core copes with both.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use futures::TryStreamExt;
use object_store::aws::AmazonS3;
use object_store::local::LocalFileSystem;
use object_store::path::Path as ObjectPath;
use object_store::{
    Error as StoreError, ObjectStore, ObjectStoreExt, PutMode, PutPayload, UpdateVersion,
};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::core::{Cred, ETag, Key, Record, Time};

pub struct Store {
    objects: Arc<dyn ObjectStore>,
    prefix: String,
    /// One record write at a time from this process. The local backend can't
    /// make a write conditional, so this is what keeps its read-then-write safe.
    writes: Mutex<()>,
}

const FORMAT: u32 = 1;
const USED: &str = ".used";

#[derive(serde::Serialize, serde::Deserialize)]
struct Header<'a> {
    v: u32,
    #[serde(borrow)]
    etag: Cow<'a, str>,
    /// Milliseconds since the Unix epoch. Absent in records written before it existed.
    #[serde(default)]
    published: Option<u64>,
}

impl Store {
    /// Records under `dir`, created if missing.
    pub fn local(dir: &std::path::Path) -> std::io::Result<Store> {
        std::fs::create_dir_all(dir)?;
        let fs = LocalFileSystem::new_with_prefix(dir)
            .map_err(std::io::Error::other)?
            .with_automatic_cleanup(true);
        Ok(Store {
            objects: Arc::new(fs),
            prefix: String::new(),
            writes: Mutex::new(()),
        })
    }

    /// Records in a bucket, under `prefix` (e.g. `hive-cdn-proxy/`).
    pub fn s3(s3: AmazonS3, prefix: impl Into<String>) -> Store {
        Store {
            objects: Arc::new(s3),
            prefix: prefix.into(),
            writes: Mutex::new(()),
        }
    }

    /// `<cred>/<sha256(path)>`: no request path ever becomes an object name.
    fn record(&self, key: &Key) -> ObjectPath {
        let path: String = Sha256::digest(key.path.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        ObjectPath::from(format!("{}{}/{path}", self.prefix, key.cred.as_str()))
    }

    fn marker(&self, key: &Key) -> ObjectPath {
        ObjectPath::from(format!("{}{USED}", self.record(key)))
    }

    pub async fn load(&self, key: &Key) -> Option<Record> {
        let found = self.objects.get(&self.record(key)).await.ok()?;
        decode(found.bytes().await.ok()?)
    }

    /// Writes the record unless the store holds a newer one, and marks it as read.
    pub async fn put(&self, key: &Key, record: &Record) {
        let Some(data) = encode(record) else {
            return;
        };
        let path = self.record(key);
        let _one_at_a_time = self.writes.lock().await;
        loop {
            let mode = match self.objects.get(&path).await {
                Err(StoreError::NotFound { .. }) => PutMode::Create,
                // can't see what's there, so don't risk replacing something newer
                Err(_) => return,
                Ok(found) => {
                    let seen = UpdateVersion {
                        e_tag: found.meta.e_tag.clone(),
                        version: found.meta.version.clone(),
                    };
                    let stored = found.bytes().await.ok().and_then(decode);
                    if stored.is_some_and(|stored| !record.may_replace(&stored)) {
                        break;
                    }
                    PutMode::Update(seen)
                }
            };
            match self.write(&path, data.clone(), mode).await {
                Ok(()) => break,
                // another replica wrote in between: look again
                Err(StoreError::Precondition { .. } | StoreError::AlreadyExists { .. }) => {}
                Err(_) => return,
            }
        }
        self.touch(key).await;
    }

    /// A single PUT is atomic: readers see the old object or the new one.
    async fn write(
        &self,
        path: &ObjectPath,
        data: Bytes,
        mode: PutMode,
    ) -> object_store::Result<()> {
        let conditional = self
            .objects
            .put_opts(path, data.clone().into(), mode.into())
            .await;
        match conditional {
            // the local backend only does create-if-missing; `writes` covers this process
            // ponytail: a volume shared by several replicas can still race here; use S3 for shared storage.
            Err(StoreError::NotImplemented { .. }) => {
                self.objects.put(path, data.into()).await.map(drop)
            }
            other => other.map(drop),
        }
    }

    pub async fn touch(&self, key: &Key) {
        let _ = self.objects.put(&self.marker(key), PutPayload::new()).await;
    }

    pub async fn delete(&self, key: &Key) {
        let _ = self.objects.delete(&self.record(key)).await;
        let _ = self.objects.delete(&self.marker(key)).await;
    }

    /// Everything stored under a revoked key.
    pub async fn delete_cred(&self, cred: &Cred) {
        let dir = ObjectPath::from(format!("{}{}", self.prefix, cred.as_str()));
        let Ok(found) = self.objects.list(Some(&dir)).try_collect::<Vec<_>>().await else {
            return;
        };
        for meta in found {
            let _ = self.objects.delete(&meta.location).await;
        }
    }

    /// Deletes records not written or marked as read since `unused_before`. Only
    /// ever called while the CDN is answering, so whatever goes can be fetched again.
    pub async fn sweep(&self, unused_before: Time) {
        let root = ObjectPath::from(self.prefix.trim_end_matches('/'));
        let root = (!self.prefix.is_empty()).then_some(&root);
        let Ok(found) = self.objects.list(root).try_collect::<Vec<_>>().await else {
            return;
        };
        // the last write of either object, per record
        let mut last_used: HashMap<&str, i64> = HashMap::new();
        for meta in &found {
            let name = meta.location.as_ref();
            let record = name.strip_suffix(USED).unwrap_or(name);
            let at = meta.last_modified.timestamp_millis();
            let latest = last_used.entry(record).or_insert(at);
            *latest = (*latest).max(at);
        }
        let cutoff = unused_before.as_millis() as i64;
        for (record, _) in last_used.into_iter().filter(|(_, at)| *at < cutoff) {
            let _ = self.objects.delete(&ObjectPath::from(record)).await;
            let _ = self
                .objects
                .delete(&ObjectPath::from(format!("{record}{USED}")))
                .await;
        }
    }
}

fn encode(record: &Record) -> Option<Bytes> {
    let header = Header {
        v: FORMAT,
        etag: Cow::Borrowed(record.etag.as_str()),
        published: record.published.map(Time::as_millis),
    };
    let mut data = serde_json::to_vec(&header).ok()?;
    data.push(b'\n');
    data.extend_from_slice(&record.body);
    Some(data.into())
}

/// A format we don't know reads as a miss, not an error.
fn decode(data: Bytes) -> Option<Record> {
    let split = data.iter().position(|b| *b == b'\n')?;
    let header: Header = serde_json::from_slice(&data[..split]).ok()?;
    if header.v != FORMAT {
        return None;
    }
    Some(Record {
        etag: ETag::new(header.etag),
        body: data.slice(split + 1..),
        published: header.published.map(Time::from_millis),
    })
}
