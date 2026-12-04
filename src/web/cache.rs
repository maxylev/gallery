//! The in-process response cache and the content generation it follows.
//!
//! Entries are keyed by (language, path, normalized query) and hold the
//! rendered bytes with an ETag. An entry is valid while the content generation
//! it was rendered under is current. Pages that show rankings also depend on
//! the view epoch, which the view flusher advances.
//!
//! The generation is read from the database at most once per second: a cheap
//! `PRAGMA data_version` tells when any other connection (this process's
//! writer or another process) committed, and only then is `meta.generation`
//! read.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{body::Bytes, http::HeaderMap};
use moka::sync::Cache;

use crate::db::Db;

/// A response kept for reuse.
#[derive(Clone)]
pub struct Entry {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub etag: String,
    pub generation: u64,
    /// The view epoch the entry was rendered under, for ranking pages.
    pub epoch: Option<u64>,
}

/// Marks a response (in its extensions) that shows rankings.
#[derive(Debug, Clone, Copy)]
pub struct RankingDependent;

/// Marks a request whose response must not be cached or shared (set by staff authentication).
#[derive(Debug, Clone, Copy)]
pub struct CacheBypass;

/// Entries larger than this are not cached.
const MAX_BODY: usize = 2 * 1024 * 1024;
const CHECK_EVERY: Duration = Duration::from_secs(1);
/// The longest an entry lives, bounding how stale view counts on pages can get.
const MAX_AGE: Duration = Duration::from_secs(600);

pub type Key = (String, String);

pub struct ResponseCache {
    entries: Cache<Key, Arc<Entry>>,
    generation: AtomicU64,
    epoch: AtomicU64,
    watch: Mutex<Watch>,
}

struct Watch {
    checked: Option<Instant>,
    data_version: Option<i64>,
}

impl ResponseCache {
    /// A cache holding roughly `max_entries` pages of about 16 KiB.
    pub fn new(max_entries: u64) -> Self {
        let entries = Cache::builder()
            .max_capacity(max_entries.saturating_mul(16).max(1))
            .weigher(|_: &Key, entry: &Arc<Entry>| {
                u32::try_from(entry.body.len().div_ceil(1024).max(1)).unwrap_or(u32::MAX)
            })
            .time_to_live(MAX_AGE)
            .build();
        Self {
            entries,
            generation: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            watch: Mutex::new(Watch {
                checked: None,
                data_version: None,
            }),
        }
    }

    /// Whether the one-second pause since the last database check is over.
    /// The caller that gets `true` should [`refresh`](Self::refresh).
    pub fn due(&self) -> bool {
        let mut watch = self.watch.lock().unwrap_or_else(|e| e.into_inner());
        let due = watch.checked.is_none_or(|at| at.elapsed() >= CHECK_EVERY);
        if due {
            watch.checked = Some(Instant::now());
        }
        due
    }

    /// The content generation as last read.
    pub fn current(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// The content generation, refreshed from the database at most once per second.
    pub fn generation(&self, db: &Db) -> u64 {
        if self.due() {
            self.refresh(db);
        }
        self.current()
    }

    /// Read the database now (ignoring the one-second pause).
    pub fn refresh(&self, db: &Db) {
        let version = db.data_version().ok();
        let unchanged = {
            let mut watch = self.watch.lock().unwrap_or_else(|e| e.into_inner());
            let same = version.is_some() && watch.data_version == version;
            watch.data_version = version;
            watch.checked = Some(Instant::now());
            same
        };
        if !unchanged && let Ok(generation) = db.generation() {
            self.generation.fetch_max(generation, Ordering::AcqRel);
        }
    }

    /// Declare the content changed by this process (a write that bypassed the database).
    pub fn bump(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Rankings changed: view counters were flushed.
    pub fn bump_epoch(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// The cached entry for `key` if it is still valid.
    pub fn get(&self, key: &Key, generation: u64) -> Option<Arc<Entry>> {
        let entry = self.entries.get(key)?;
        let current =
            entry.generation == generation && entry.epoch.is_none_or(|epoch| epoch == self.epoch());
        current.then_some(entry)
    }

    pub fn insert(&self, key: Key, entry: Entry) {
        if entry.body.len() <= MAX_BODY {
            self.entries.insert(key, Arc::new(entry));
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> u64 {
        self.entries.run_pending_tasks();
        self.entries.entry_count()
    }
}

/// The cache key of a request: a normalized query (sorted pairs, empty values
/// dropped, at most 16 pairs) so reordered parameters share an entry.
pub fn normalize_query(query: Option<&str>) -> String {
    let Some(query) = query else {
        return String::new();
    };
    let mut pairs: Vec<&str> = query.split('&').filter(|p| !p.is_empty()).collect();
    pairs.sort_unstable();
    pairs.dedup();
    pairs.truncate(16);
    pairs.join("&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_are_normalized() {
        assert_eq!(normalize_query(None), "");
        assert_eq!(normalize_query(Some("b=2&a=1&&a=1")), "a=1&b=2");
    }

    fn entry(generation: u64, epoch: Option<u64>) -> Entry {
        Entry {
            status: 200,
            headers: HeaderMap::new(),
            body: Bytes::from_static(b"x"),
            etag: "\"e\"".into(),
            generation,
            epoch,
        }
    }

    #[test]
    fn entries_follow_generation_and_epoch() {
        let cache = ResponseCache::new(10);
        let key: Key = ("en".into(), "/".into());
        cache.insert(key.clone(), entry(0, None));
        assert!(cache.get(&key, 0).is_some());
        assert!(cache.get(&key, 1).is_none());
        cache.insert(key.clone(), entry(0, Some(0)));
        assert!(cache.get(&key, 0).is_some());
        cache.bump_epoch();
        assert!(cache.get(&key, 0).is_none());
    }

    #[test]
    fn the_generation_follows_database_writes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).unwrap();
        let cache = ResponseCache::new(10);
        let start = cache.generation(&db);
        db.write(|_| Ok(())).unwrap();
        // Within the one-second pause the old value stands; a forced refresh sees the write.
        cache.refresh(&db);
        assert_eq!(cache.generation(&db), start + 1);
        // A quiet write moves data_version but not the generation.
        db.write_quiet(|_| Ok(())).unwrap();
        cache.refresh(&db);
        assert_eq!(cache.generation(&db), start + 1);
    }
}
