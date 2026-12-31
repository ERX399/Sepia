//! Short cache for the unbounded `period=all` aggregates. They scan the whole
//! request table, so a console refresh per finished request would stack full
//! scans on a large gateway. A value is served while it is younger than the
//! TTL; once it is older, the next reader recomputes, and readers arriving
//! during that recomputation still get the previous value (at most one refresh
//! old). On a cold miss, other readers wait for the first result instead.
//! Ordinary writes rely on the TTL; a manual clear also revokes pending reads.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::watch;

#[derive(Clone)]
pub struct AllTimeCache {
    inner: Arc<Mutex<HashMap<String, Cached>>>,
    ttl: Duration,
}

struct Cached {
    // A cold refresh has no result yet. It must miss both reads.
    value: Option<Value>,
    at: Instant,
    // The only sender lives here. Replacing or releasing the claim closes
    // the channel, even if a cold waiter has not polled its receiver yet.
    refreshing: Option<watch::Sender<()>>,
}

impl Cached {
    fn new(value: Option<Value>) -> Self {
        Self {
            value,
            at: Instant::now(),
            refreshing: None,
        }
    }

    fn try_refresh(&mut self) -> Result<watch::Receiver<()>, watch::Receiver<()>> {
        if let Some(done) = &self.refreshing {
            return Err(done.subscribe());
        }
        let (sender, claim) = watch::channel(());
        self.refreshing = Some(sender);
        Ok(claim)
    }

    fn owns(&self, claim: &watch::Receiver<()>) -> bool {
        self.refreshing
            .as_ref()
            .is_some_and(|owner| owner.subscribe().same_channel(claim))
    }
}

/// Owns the refresh claim across the await, including cancellation and unwinding.
struct RefreshGuard<'a> {
    cache: &'a AllTimeCache,
    key: &'a str,
    // A receiver identifies this refresh without keeping its sender alive.
    claim: watch::Receiver<()>,
    armed: bool,
}

impl RefreshGuard<'_> {
    fn store(mut self, value: Value) {
        let mut entries = self.cache.inner.lock().unwrap();
        if let Some(entry) = entries.get_mut(self.key)
            && entry.owns(&self.claim)
        {
            *entry = Cached::new(Some(value));
        }
        // The store released this claim. A new reader may already own the next one.
        self.armed = false;
    }
}

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.cache.release(self.key, Some(&self.claim));
        }
    }
}

impl Default for AllTimeCache {
    fn default() -> Self {
        Self::shared(Duration::from_secs(60))
    }
}

impl AllTimeCache {
    /// A zero TTL never serves a stored value: every reader computes.
    pub fn disabled() -> Self {
        Self::shared(Duration::ZERO)
    }

    pub fn shared(ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            ttl,
        }
    }

    /// The stored value while it is within the TTL.
    pub fn fresh(&self, key: &str) -> Option<Value> {
        let entries = self.inner.lock().unwrap();
        entries
            .get(key)
            .filter(|entry| entry.at.elapsed() < self.ttl)
            .and_then(|entry| entry.value.clone())
    }

    /// The stored value regardless of age; `None` while the very first read of
    /// the key is still running.
    pub fn stale(&self, key: &str) -> Option<Value> {
        let entries = self.inner.lock().unwrap();
        entries.get(key).and_then(|entry| entry.value.clone())
    }

    pub(crate) async fn get_or_compute<F, Fut>(
        &self,
        key: &str,
        compute: F,
    ) -> Result<Value, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Value, String>>,
    {
        if self.ttl.is_zero() {
            return compute().await;
        }
        let claim = loop {
            // Check freshness and claim or subscribe under one lock. A waiter
            // rechecks after wakeup so only one retries a failed/cancelled read.
            let mut done = {
                let mut entries = self.inner.lock().unwrap();
                let entry = entries
                    .entry(key.to_owned())
                    .or_insert_with(|| Cached::new(None));
                if let Some(value) = &entry.value
                    && (entry.refreshing.is_some() || entry.at.elapsed() < self.ttl)
                {
                    return Ok(value.clone());
                }
                match entry.try_refresh() {
                    Ok(claim) => break claim,
                    Err(done) => done,
                }
            };
            let _ = done.changed().await;
        };
        let refresh = RefreshGuard {
            cache: self,
            key,
            claim,
            armed: true,
        };
        let value = compute().await?;
        refresh.store(value.clone());
        Ok(value)
    }

    /// Claims the refresh for `key`; `false` when another reader already holds it.
    pub fn begin_refresh(&self, key: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .entry(key.to_owned())
            .or_insert_with(|| Cached::new(None))
            .try_refresh()
            .is_ok()
    }

    pub fn store(&self, key: &str, value: Value) {
        let mut entries = self.inner.lock().unwrap();
        entries.insert(key.to_string(), Cached::new(Some(value)));
    }

    pub(crate) fn invalidate(&self) {
        self.inner.lock().unwrap().clear();
    }

    /// Releases a failed refresh; the previous value is kept.
    pub fn end_refresh(&self, key: &str) {
        self.release(key, None);
    }

    fn release(&self, key: &str, claim: Option<&watch::Receiver<()>>) {
        let mut entries = self.inner.lock().unwrap();
        if let Some(entry) = entries.get_mut(key)
            && claim.is_none_or(|claim| entry.owns(claim))
        {
            if entry.value.is_some() {
                entry.refreshing = None;
            } else {
                entries.remove(key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cache(ttl: Duration) -> AllTimeCache {
        AllTimeCache::shared(ttl)
    }

    #[test]
    fn a_stored_value_is_fresh_within_the_ttl_and_stale_after_it() {
        let cache = cache(Duration::from_millis(40));
        assert!(cache.fresh("k").is_none());
        assert!(cache.begin_refresh("k"));
        cache.store("k", json!({"requests": 1}));
        assert_eq!(cache.fresh("k"), Some(json!({"requests": 1})));
        std::thread::sleep(Duration::from_millis(60));
        assert!(cache.fresh("k").is_none());
        assert!(cache.begin_refresh("k"));
        assert!(!cache.begin_refresh("k"));
        assert_eq!(cache.stale("k"), Some(json!({"requests": 1})));
    }

    #[test]
    fn one_refresh_at_a_time_and_no_value_before_the_first_computation() {
        let cache = cache(Duration::from_millis(40));
        assert!(cache.begin_refresh("k"));
        assert!(!cache.begin_refresh("k"));
        // A concurrent reader has no previous value and must wait for the first.
        assert!(cache.fresh("k").is_none());
        assert!(cache.stale("k").is_none());
        cache.store("k", json!({"requests": 1}));
        assert!(cache.begin_refresh("k"));
        assert_eq!(cache.stale("k"), Some(json!({"requests": 1})));
    }

    #[test]
    fn a_failed_first_read_leaves_no_entry_and_can_retry() {
        let cache = AllTimeCache::default();
        assert!(cache.begin_refresh("k"));
        cache.end_refresh("k");
        assert!(!cache.inner.lock().unwrap().contains_key("k"));
        assert!(cache.begin_refresh("k"));
    }

    #[test]
    fn a_failed_refresh_releases_the_claim_and_keeps_the_previous_value() {
        let cache = cache(Duration::from_millis(40));
        assert!(cache.begin_refresh("k"));
        cache.store("k", json!({"requests": 1}));
        assert!(cache.begin_refresh("k"));
        cache.end_refresh("k");
        assert!(cache.begin_refresh("k"));
        assert_eq!(cache.stale("k"), Some(json!({"requests": 1})));
    }

    #[tokio::test]
    async fn clearing_a_cold_miss_wakes_waiters_and_rejects_late_results() {
        let cache = AllTimeCache::default();
        let (release, hold) = tokio::sync::oneshot::channel();
        let mut old = std::pin::pin!(cache.get_or_compute("usage", || async {
            hold.await.unwrap();
            Ok(json!(1))
        }));
        let mut waiter = std::pin::pin!(cache.get_or_compute("usage", || async { Ok(json!(0)) }));
        tokio::select! {
            biased;
            _ = &mut old => panic!("the original read must be in flight"),
            _ = &mut waiter => panic!("a cold reader must wait for the owner"),
            _ = std::future::ready(()) => {}
        }
        cache.invalidate();
        let fresh = tokio::time::timeout(Duration::from_secs(2), &mut waiter)
            .await
            .expect("clearing the cache must release the cold waiter")
            .unwrap();
        assert_eq!(fresh, json!(0));
        release.send(()).unwrap();
        assert_eq!(old.await.unwrap(), json!(1));
        assert_eq!(cache.fresh("usage"), Some(json!(0)));
    }

    async fn check_pending_replacement(cancel_old: bool) {
        use crate::job_test::Pause;
        use tokio::sync::oneshot;

        let cache = AllTimeCache::default();
        let (release, hold) = oneshot::channel();
        let mut old = Box::pin(cache.get_or_compute("usage", || async {
            hold.await.unwrap();
            Ok(json!(1))
        }));
        assert!(futures_util::poll!(&mut old).is_pending());

        // Give the cold waiter its own waker. Only invalidation should wake it
        // to start computing, and it must keep the new claim until released.
        let (waiting, subscribed) = oneshot::channel();
        let replacement = Pause::default();
        let (mut claimed, finish) = replacement.arm();
        let reader = cache.clone();
        let waiter = tokio::spawn(async move {
            let mut read = std::pin::pin!(reader.get_or_compute("usage", || async {
                replacement.wait().await;
                Ok(json!(0))
            }));
            assert!(futures_util::poll!(&mut read).is_pending());
            waiting.send(()).unwrap();
            read.await.unwrap()
        });
        subscribed.await.unwrap();
        assert!(futures_util::poll!(&mut claimed).is_pending());
        cache.invalidate();
        claimed.await.unwrap();

        if cancel_old {
            drop(old);
        } else {
            release.send(()).unwrap();
            assert_eq!(old.await.unwrap(), json!(1));
        }

        let mut third = std::pin::pin!(cache.get_or_compute("usage", || async {
            panic!("old owner released the replacement claim")
        }));
        assert!(
            futures_util::poll!(&mut third).is_pending(),
            "old owner published a value over the replacement claim"
        );
        assert_eq!(cache.stale("usage"), None);
        finish.send(()).unwrap();
        assert_eq!(waiter.await.unwrap(), json!(0));
        assert_eq!(third.await.unwrap(), json!(0));
        assert_eq!(cache.fresh("usage"), Some(json!(0)));
    }

    #[tokio::test]
    async fn a_late_result_cannot_overwrite_a_pending_replacement() {
        tokio::time::timeout(Duration::from_secs(2), check_pending_replacement(false))
            .await
            .expect("the cold waiter and its follower must wake");
    }

    #[tokio::test]
    async fn cancellation_cannot_release_a_pending_replacement() {
        tokio::time::timeout(Duration::from_secs(2), check_pending_replacement(true))
            .await
            .expect("the cold waiter and its follower must wake");
    }

    #[test]
    fn a_zero_ttl_never_serves_a_stored_value() {
        let cache = AllTimeCache::disabled();
        assert!(cache.begin_refresh("k"));
        cache.store("k", json!({"requests": 1}));
        assert!(cache.fresh("k").is_none());
        // Still exact: the next reader computes.
        assert!(cache.begin_refresh("k"));
    }
}
