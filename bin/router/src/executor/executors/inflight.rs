use std::{
    future::Future,
    hash::{BuildHasher, BuildHasherDefault, Hash},
    sync::Arc,
};

use ahash::AHasher;
use dashmap::{mapref::entry::Entry, DashMap};
use tokio::sync::OnceCell;

pub type ABuildHasher = BuildHasherDefault<AHasher>;
type InFlightValue<V> = Arc<V>;
type InFlightCell<V> = Arc<OnceCell<InFlightValue<V>>>;
type InFlightInnerMap<K, V, S> = DashMap<K, InFlightCell<V>, S>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InFlightRole {
    Leader,
    Joiner,
}

pub struct InFlightMap<K, V, S = ABuildHasher> {
    inner: Arc<InFlightInnerMap<K, V, S>>,
}

impl<K, V, S> Clone for InFlightMap<K, V, S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<K, V> Default for InFlightMap<K, V, ABuildHasher>
where
    K: Eq + Hash,
{
    fn default() -> Self {
        Self::with_hasher(ABuildHasher::default())
    }
}

impl<K, V, S> InFlightMap<K, V, S>
where
    K: Eq + Hash,
    S: BuildHasher + Clone,
{
    #[inline]
    pub fn with_hasher(hasher: S) -> Self {
        Self {
            inner: Arc::new(DashMap::with_hasher(hasher)),
        }
    }

    #[inline]
    pub fn claim(&self, key: K) -> InFlightClaim<K, V, S>
    where
        K: Clone,
    {
        match self.inner.entry(key.clone()) {
            Entry::Occupied(entry) => InFlightClaim {
                key,
                cell: entry.get().clone(),
                map: self.clone(),
            },
            Entry::Vacant(entry) => {
                let cell = Arc::new(OnceCell::new());
                entry.insert(cell.clone());
                InFlightClaim {
                    key,
                    cell,
                    map: self.clone(),
                }
            }
        }
    }

    #[cfg(feature = "testing")]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    #[inline]
    pub fn remove(&self, key: &K) {
        self.inner.remove(key);
    }
}

pub struct InFlightClaim<K, V, S = ABuildHasher> {
    key: K,
    cell: InFlightCell<V>,
    map: InFlightMap<K, V, S>,
}

impl<K, V, S> InFlightClaim<K, V, S>
where
    K: Eq + Hash + Clone,
    S: BuildHasher + Clone,
{
    #[inline]
    pub async fn get_or_try_init<E, F, Fut>(self, init: F) -> Result<(Arc<V>, InFlightRole), E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, E>>,
    {
        let mut did_initialize = false;
        let InFlightClaim { key, map, cell } = self;

        let value = cell
            .get_or_try_init(|| {
                did_initialize = true;
                async {
                    let _cleanup = InFlightCleanupGuard {
                        key,
                        map,
                        cell: cell.clone(),
                    };
                    init().await.map(Arc::new)
                }
            })
            .await?
            .clone();

        let role = if did_initialize {
            InFlightRole::Leader
        } else {
            InFlightRole::Joiner
        };

        Ok((value, role))
    }

    /// Like [`get_or_try_init`](Self::get_or_try_init), but passes the cleanup guard to the
    /// caller. The caller is responsible for dropping the guard when deduplication should end.
    /// This is useful for long-lived operations like subscriptions where the deduplication
    /// window extends beyond the init future.
    ///
    /// The leader receives the original value and only a clone is cached for joiners. Joiners
    /// get the result of `try_join` on the cached value. If `try_join` returns `None`, the
    /// cached value has expired, so the stale entry is dropped and a fresh claim is made.
    #[inline]
    pub async fn get_or_try_init_with_guard<E, F, Fut>(
        mut self,
        init: F,
        try_join: impl Fn(&V) -> Option<V>,
    ) -> Result<(V, InFlightRole), E>
    where
        V: Clone,
        F: FnOnce(InFlightCleanupGuard<K, V, S>) -> Fut,
        Fut: Future<Output = Result<V, E>>,
    {
        let mut init = Some(init);
        loop {
            let mut leader = None;
            let value = self
                .cell
                .get_or_try_init(|| async {
                    let guard = InFlightCleanupGuard {
                        key: self.key.clone(),
                        map: self.map.clone(),
                        cell: self.cell.clone(),
                    };
                    let value = init.take().expect("only the leader initializes")(guard).await?;
                    let cached = Arc::new(value.clone());
                    leader = Some(value);
                    Ok::<_, E>(cached)
                })
                .await?;

            if let Some(value) = leader {
                return Ok((value, InFlightRole::Leader));
            }

            {
                // holding the entry serializes joins with each other and with the old
                // producer's cleanup guard
                let entry = self.map.inner.entry(self.key.clone());
                if let Some(joined) = try_join(value) {
                    return Ok((joined, InFlightRole::Joiner));
                }
                if let Entry::Occupied(entry) = entry {
                    if Arc::ptr_eq(entry.get(), &self.cell) {
                        entry.remove();
                    }
                }
            }
            self = self.map.claim(self.key);
        }
    }
}

pub struct InFlightCleanupGuard<K, V, S = ABuildHasher>
where
    K: Eq + Hash,
    S: BuildHasher + Clone,
{
    key: K,
    map: InFlightMap<K, V, S>,
    cell: InFlightCell<V>,
}

impl<K, V, S> Drop for InFlightCleanupGuard<K, V, S>
where
    K: Eq + Hash,
    S: BuildHasher + Clone,
{
    fn drop(&mut self) {
        // It's important to remove the entry from the map before returning the result.
        // This ensures that once the OnceCell is set, no future requests can join it.
        // The cache is for the lifetime of the in-flight request only.
        // a new producer may already own this key
        self.map
            .inner
            .remove_if(&self.key, |_, cell| Arc::ptr_eq(cell, &self.cell));
    }
}

#[cfg(test)]
mod tests {
    use super::{InFlightMap, InFlightRole};
    use std::future::ready;

    #[tokio::test]
    async fn guarded_joiner_shares_a_value_whose_guard_dropped_during_init() {
        let map = InFlightMap::<u8, u8>::default();
        let leader = map.claim(1);
        let joiner = map.claim(1);

        // like a subscription that resolves to a single response
        let (value, role) = leader
            .get_or_try_init_with_guard(
                |guard| {
                    drop(guard);
                    ready(Ok::<_, ()>(7))
                },
                |v| Some(*v),
            )
            .await
            .unwrap();
        assert_eq!((value, role), (7, InFlightRole::Leader));

        let (value, role) = joiner
            .get_or_try_init_with_guard(|_| ready(Err(())), |v| Some(*v))
            .await
            .unwrap();
        assert_eq!((value, role), (7, InFlightRole::Joiner));
    }
}
