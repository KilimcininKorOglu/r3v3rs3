//! Cached responses that the nodes of a cluster share. A node queues a stored response for the
//! store and does not wait for the write. On a local miss, a node reads the store once with a short
//! timeout, so a slow store does not delay the request much.

use crate::clock::unix_ms;
use base64::{Engine, engine::general_purpose::STANDARD};
use r3v3rs3_api::id::ShortId;
use serde_derive::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// A response that stays fresh for a shorter time stays on the node that stored it.
pub const MIN_SHARED_FRESHNESS: Duration = Duration::from_secs(60);
/// The longest wait for the store on a local miss.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_millis(100);
/// The time that a shared response stays in the store after it becomes stale, so a node can
/// revalidate it.
const REVALIDATION_WINDOW: Duration = Duration::from_secs(3600);
const WRITE_QUEUE: usize = 64;
/// The bytes of a stored response besides its body and headers.
const ENTRY_OVERHEAD: u64 = 256;

/// A stored response in the form that the store keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// The request header values of the header names in `Vary`.
    pub vary: Vec<(String, Option<String>)>,
    /// The age in seconds when the node received the response.
    pub initial_age: u64,
    /// The freshness lifetime in seconds.
    pub freshness: u64,
    /// The Unix time in milliseconds when the node stored the response.
    pub stored_at: u64,
    /// The body in base64.
    pub body: String,
}

impl SharedResponse {
    pub fn encode_body(body: &[u8]) -> String {
        STANDARD.encode(body)
    }

    pub fn decode_body(&self) -> anyhow::Result<Vec<u8>> {
        Ok(STANDARD.decode(&self.body)?)
    }

    /// The Unix time in milliseconds after which no node uses the response.
    pub fn expires_at(&self) -> u64 {
        let lifetime = Duration::from_secs(self.freshness.saturating_sub(self.initial_age));
        let lifetime = (lifetime + REVALIDATION_WINDOW).as_millis() as u64;
        self.stored_at.saturating_add(lifetime)
    }

    fn size(&self) -> u64 {
        let headers: usize = self
            .headers
            .iter()
            .map(|(name, value)| name.len() + value.len())
            .sum();
        (self.body.len() + headers) as u64 + ENTRY_OVERHEAD
    }
}

#[async_trait::async_trait]
pub trait SharedCacheStore: Send + Sync {
    /// The largest response in bytes that the store keeps.
    fn max_value_size(&self) -> u64;

    async fn put_response(
        &self,
        proxy: ShortId,
        key: &str,
        response: &SharedResponse,
    ) -> anyhow::Result<()>;

    async fn get_response(
        &self,
        proxy: ShortId,
        key: &str,
    ) -> anyhow::Result<Option<SharedResponse>>;

    async fn delete_response(&self, _proxy: ShortId, _key: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

enum ShareCommand {
    Put(String, SharedResponse),
    Delete(String),
}

/// The bytes of the responses that the share accepted, by key.
#[derive(Default)]
struct Budget {
    used: u64,
    /// The size of the response of each key and the Unix time in milliseconds when it expires.
    entries: HashMap<String, (u64, u64)>,
}

impl Budget {
    /// Whether `size` more bytes fit. A full budget first gives up the expired responses.
    fn fits(&mut self, size: u64, replaced: u64, max_size: u64) -> bool {
        let fits = |used: u64| used.saturating_sub(replaced).saturating_add(size) <= max_size;
        if fits(self.used) {
            return true;
        }
        let now = unix_ms();
        self.entries.retain(|_, (_, expires_at)| *expires_at > now);
        self.used = self.entries.values().map(|(size, _)| size).sum();
        fits(self.used)
    }

    /// Takes the bytes of a response and gives up the bytes of the response that it replaces.
    fn reserve(&mut self, key: &str, size: u64, expires_at: u64, max_size: u64) -> bool {
        let replaced = self.entries.get(key).map_or(0, |(size, _)| *size);
        if !self.fits(size, replaced, max_size) {
            return false;
        }
        self.release(key);
        self.used = self.used.saturating_add(size);
        self.entries.insert(key.to_string(), (size, expires_at));
        true
    }

    fn release(&mut self, key: &str) {
        if let Some((size, _)) = self.entries.remove(key) {
            self.used = self.used.saturating_sub(size);
        }
    }

    /// Gives up the bytes of a response that did not reach the store, unless a newer response
    /// of the key took its place.
    fn release_failed(&mut self, key: &str, expires_at: u64) {
        if self
            .entries
            .get(key)
            .is_some_and(|entry| entry.1 == expires_at)
        {
            self.release(key);
        }
    }
}

fn lock(budget: &Mutex<Budget>) -> MutexGuard<'_, Budget> {
    budget
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The shared responses of the cache of one proxy.
pub struct CacheShare {
    proxy: ShortId,
    store: Arc<dyn SharedCacheStore>,
    writes: mpsc::Sender<ShareCommand>,
    /// The Unix time in milliseconds of the last purge. Older responses do not count.
    purged_at: AtomicU64,
    max_size: u64,
    budget: Arc<Mutex<Budget>>,
}

impl fmt::Debug for CacheShare {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheShare")
            .field("proxy", &self.proxy)
            .field("purged_at", &self.purged_at)
            .field("max_size", &self.max_size)
            .field("current_size", &lock(&self.budget).used)
            .finish_non_exhaustive()
    }
}

impl CacheShare {
    /// Starts the task that writes the queued responses. The task stops when the share is dropped.
    pub fn new(
        proxy: ShortId,
        store: Arc<dyn SharedCacheStore>,
        purged_at: u64,
        max_size: u64,
    ) -> Self {
        let (writes, queue) = mpsc::channel(WRITE_QUEUE);
        let budget = Arc::new(Mutex::new(Budget::default()));
        let writer = Writer {
            proxy,
            store: store.clone(),
            budget: budget.clone(),
        };
        tokio::spawn(writer.run(queue));
        Self {
            proxy,
            store,
            writes,
            purged_at: AtomicU64::new(purged_at),
            max_size,
            budget,
        }
    }

    /// Whether a response with this remaining freshness and body size can go to the store. The
    /// check runs before the node encodes the response.
    pub fn accepts(&self, remaining_freshness: Duration, body_len: usize) -> bool {
        let encoded_len = (body_len as u64).div_ceil(3) * 4;
        let entry_size = encoded_len + ENTRY_OVERHEAD;
        remaining_freshness >= MIN_SHARED_FRESHNESS
            && entry_size <= self.store.max_value_size()
            && lock(&self.budget).fits(entry_size, 0, self.max_size)
    }

    /// Queues a response for the other nodes. A full queue drops the response.
    pub fn offer(&self, key: &str, response: SharedResponse) {
        let size = response.size();
        if size > self.store.max_value_size() || response.stored_at < self.purged_at() {
            return;
        }
        let expires_at = response.expires_at();
        if !lock(&self.budget).reserve(key, size, expires_at, self.max_size) {
            debug!(proxy = %self.proxy, "shared cache byte budget exceeded, so a response stays local");
            return;
        }
        if self
            .writes
            .try_send(ShareCommand::Put(key.to_string(), response))
            .is_err()
        {
            lock(&self.budget).release_failed(key, expires_at);
            debug!(proxy = %self.proxy, "the shared cache queue is full, so a response stays local");
        }
    }

    /// Queues an invalidation for the other nodes.
    pub fn invalidate(&self, key: &str) {
        lock(&self.budget).release(key);
        if self
            .writes
            .try_send(ShareCommand::Delete(key.to_string()))
            .is_err()
        {
            debug!(proxy = %self.proxy, "the shared cache queue is full, so an invalidation was dropped");
        }
    }

    /// The response in the store. `None` when the store has no response, when the response is
    /// older than the last purge, or when the store does not answer in [`LOOKUP_TIMEOUT`].
    pub async fn lookup(&self, key: &str) -> Option<SharedResponse> {
        let get = self.store.get_response(self.proxy, key);
        match tokio::time::timeout(LOOKUP_TIMEOUT, get).await {
            Ok(Ok(response)) => response.filter(|response| response.stored_at >= self.purged_at()),
            Ok(Err(err)) => {
                warn!(proxy = %self.proxy, "failed to read a shared response: {err:#}");
                None
            }
            Err(_) => {
                debug!(proxy = %self.proxy, "the store did not return a shared response in time");
                None
            }
        }
    }

    pub fn purge(&self, at: u64) {
        self.purged_at.fetch_max(at, Ordering::Relaxed);
        *lock(&self.budget) = Budget::default();
    }

    fn purged_at(&self) -> u64 {
        self.purged_at.load(Ordering::Relaxed)
    }
}

/// The task that writes the queued responses of one share.
struct Writer {
    proxy: ShortId,
    store: Arc<dyn SharedCacheStore>,
    budget: Arc<Mutex<Budget>>,
}

impl Writer {
    async fn run(self, mut queue: mpsc::Receiver<ShareCommand>) {
        let proxy = self.proxy;
        while let Some(cmd) = queue.recv().await {
            match cmd {
                ShareCommand::Put(key, response) => {
                    if let Err(err) = self.store.put_response(proxy, &key, &response).await {
                        lock(&self.budget).release_failed(&key, response.expires_at());
                        warn!(%proxy, "failed to share a cached response: {err:#}");
                    }
                }
                ShareCommand::Delete(key) => {
                    if let Err(err) = self.store.delete_response(proxy, &key).await {
                        warn!(%proxy, "failed to delete a shared cached response: {err:#}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MemoryCache {
        responses: Mutex<HashMap<String, SharedResponse>>,
        /// Makes every write fail.
        refuses_writes: bool,
    }

    #[async_trait::async_trait]
    impl SharedCacheStore for MemoryCache {
        fn max_value_size(&self) -> u64 {
            1024
        }

        async fn put_response(
            &self,
            _proxy: ShortId,
            key: &str,
            response: &SharedResponse,
        ) -> anyhow::Result<()> {
            anyhow::ensure!(!self.refuses_writes, "the store refuses the write");
            let mut responses = self.responses.lock().unwrap();
            responses.insert(key.to_string(), response.clone());
            Ok(())
        }

        async fn get_response(
            &self,
            _proxy: ShortId,
            key: &str,
        ) -> anyhow::Result<Option<SharedResponse>> {
            Ok(self.responses.lock().unwrap().get(key).cloned())
        }

        async fn delete_response(&self, _proxy: ShortId, key: &str) -> anyhow::Result<()> {
            let mut responses = self.responses.lock().unwrap();
            responses.remove(key);
            Ok(())
        }
    }

    fn response(stored_at: u64, body: &[u8]) -> SharedResponse {
        SharedResponse {
            status: 200,
            headers: vec![("cache-control".into(), "max-age=120".into())],
            vary: Vec::new(),
            initial_age: 20,
            freshness: 120,
            stored_at,
            body: SharedResponse::encode_body(body),
        }
    }

    #[test]
    fn a_response_expires_after_its_freshness_and_the_revalidation_window() {
        let response = response(1000, b"body");
        assert_eq!(response.expires_at(), 1000 + 100_000 + 3_600_000);
        assert_eq!(response.decode_body().unwrap(), b"body");
    }

    #[tokio::test]
    async fn only_fresh_small_responses_after_the_last_purge_are_shared() {
        let store = Arc::new(MemoryCache::default());
        let share = CacheShare::new("web".parse().unwrap(), store.clone(), 500, 10_000);
        assert!(share.accepts(Duration::from_secs(60), 500));
        assert!(!share.accepts(Duration::from_secs(59), 10));
        assert!(!share.accepts(Duration::from_secs(600), 600));

        share.offer("old", response(400, b"old"));
        share.offer("large", response(600, &[0; 800]));
        share.offer("new", response(600, b"new"));
        let mut shared = None;
        for _ in 0..50 {
            shared = share.lookup("new").await;
            if shared.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(shared, Some(response(600, b"new")));
        assert_eq!(share.lookup("old").await, None);
        assert_eq!(share.lookup("large").await, None);

        share.purge(700);
        assert_eq!(share.lookup("new").await, None);
    }

    #[tokio::test]
    async fn shared_cache_enforces_byte_budget() {
        let store = Arc::new(MemoryCache::default());
        let share = CacheShare::new("web".parse().unwrap(), store.clone(), 0, 600);
        // An entry of ~300 bytes fits within 600
        let r1 = response(unix_ms(), b"first");
        share.offer("first", r1);
        let mut shared = None;
        for _ in 0..50 {
            shared = share.lookup("first").await;
            if shared.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(shared.is_some());

        // A second entry would push total above 600 bytes, so it is rejected
        let r2 = response(
            unix_ms(),
            b"second-larger-body-that-exceeds-remaining-budget",
        );
        assert!(!share.accepts(Duration::from_secs(120), 200));
        share.offer("second", r2);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(share.lookup("second").await, None);
    }

    #[tokio::test]
    async fn cache_share_invalidates_entry_in_shared_store() {
        let store = Arc::new(MemoryCache::default());
        let proxy: ShortId = "shrinv".parse().unwrap();
        let share = CacheShare::new(proxy, store.clone(), 0, 1024 * 1024);
        share.offer("key1", response(1000, b"data"));
        for _ in 0..50 {
            if store.responses.lock().unwrap().contains_key("key1") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(store.responses.lock().unwrap().contains_key("key1"));

        share.invalidate("key1");
        for _ in 0..50 {
            if !store.responses.lock().unwrap().contains_key("key1") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!store.responses.lock().unwrap().contains_key("key1"));
    }

    /// Whether a response with a body of 200 bytes (524 bytes in the store) still fits.
    fn has_room(share: &CacheShare) -> bool {
        share.accepts(Duration::from_secs(120), 200)
    }

    /// The byte budget limits the responses that the store holds now, not every response that
    /// the share ever accepted. A response that was invalidated, replaced or that expired must
    /// give its bytes back, or the share refuses every response after `max_size` bytes of
    /// traffic until a purge.
    #[tokio::test]
    async fn the_budget_counts_only_the_responses_that_the_store_still_holds() {
        let store = Arc::new(MemoryCache::default());
        let share = CacheShare::new("web".parse().unwrap(), store, 0, 600);

        // Each response takes 288 bytes: the second update of one key replaces the first.
        share.offer("page", response(unix_ms(), b"first"));
        share.offer("page", response(unix_ms(), b"again"));
        assert!(
            share.accepts(Duration::from_secs(120), 30),
            "a replaced key"
        );
        assert!(!has_room(&share));

        share.invalidate("page");
        assert!(has_room(&share), "an invalidated key");

        // Stored in 1970, so no node uses this response any more.
        share.offer("old", response(1000, b"first"));
        assert!(has_room(&share), "an expired response");
    }

    /// A response that the store refused is not in the store, so it must not use the budget.
    #[tokio::test]
    async fn a_failed_write_gives_its_bytes_back() {
        let store = Arc::new(MemoryCache {
            refuses_writes: true,
            ..Default::default()
        });
        let share = CacheShare::new("web".parse().unwrap(), store, 0, 600);
        share.offer("page", response(unix_ms(), b"first"));
        for _ in 0..50 {
            if has_room(&share) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(has_room(&share));
    }
}
