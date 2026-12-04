//! View counting: beacon validation, per-visitor dedupe, in-memory aggregation
//! and periodic flushing to the database.
//!
//! Counters live in a map until the flusher writes them with
//! [`Db::write_quiet`], so counting never invalidates cached pages. Dedupe
//! remembers a salted hash of (visitor, target) in two time buckets, so a
//! repeat view inside the window counts once. The window is therefore between
//! one and two times `views.dedupe_window_secs`.

use std::{
    collections::{HashMap, HashSet},
    hash::{BuildHasher, RandomState},
    net::IpAddr,
    sync::Mutex,
};

use crate::{
    config::ViewsConfig,
    db::{
        Db,
        views::{Increment, ViewKind, apply, prune},
    },
    util::{now, unix_day},
};

/// Most distinct pages waiting for a flush.
const MAX_PENDING: usize = 100_000;
/// Most remembered (visitor, page) pairs per time bucket.
const MAX_SEEN: usize = 200_000;

#[derive(Default)]
struct Dedupe {
    bucket: i64,
    current: HashSet<u64>,
    previous: HashSet<u64>,
}

/// Parse a beacon body: `g:<id>` or `i:<id>`.
pub fn parse_beacon(body: &[u8]) -> Option<(ViewKind, i64)> {
    let text = std::str::from_utf8(body).ok()?.trim();
    let (kind, id) = text.split_once(':')?;
    let kind = match kind {
        "g" => ViewKind::Gallery,
        "i" => ViewKind::Item,
        _ => return None,
    };
    if id.is_empty() || id.len() > 18 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id: i64 = id.parse().ok()?;
    (id > 0).then_some((kind, id))
}

/// The aggregator behind `POST /v`.
pub struct Views {
    pending: Mutex<HashMap<(ViewKind, i64), u32>>,
    dedupe: Mutex<Dedupe>,
    salt: RandomState,
    window_secs: i64,
    last_prune: Mutex<i64>,
    retention_days: u32,
}

impl Views {
    pub fn new(config: &ViewsConfig) -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            dedupe: Mutex::new(Dedupe::default()),
            salt: RandomState::new(),
            window_secs: i64::try_from(config.dedupe_window_secs).unwrap_or(i64::MAX),
            last_prune: Mutex::new(i64::MIN),
            retention_days: config.retention_days,
        }
    }

    /// Count one view unless this visitor already viewed the target recently.
    /// Returns whether it was counted.
    pub fn record(&self, ip: IpAddr, kind: ViewKind, id: i64) -> bool {
        self.record_at(ip, kind, id, now())
    }

    fn record_at(&self, ip: IpAddr, kind: ViewKind, id: i64, at: i64) -> bool {
        if self.window_secs > 0 {
            let hash = self.salt.hash_one((ip, kind.as_str(), id));
            let bucket = at.div_euclid(self.window_secs);
            let mut dedupe = self.dedupe.lock().unwrap_or_else(|e| e.into_inner());
            if bucket != dedupe.bucket {
                let steps = bucket - dedupe.bucket;
                dedupe.previous = if steps == 1 {
                    std::mem::take(&mut dedupe.current)
                } else {
                    dedupe.current.clear();
                    HashSet::new()
                };
                dedupe.bucket = bucket;
            }
            if dedupe.current.contains(&hash) || dedupe.previous.contains(&hash) {
                return false;
            }
            if dedupe.current.len() >= MAX_SEEN {
                // Bounded memory: stop counting rather than grow.
                return false;
            }
            dedupe.current.insert(hash);
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.len() >= MAX_PENDING && !pending.contains_key(&(kind, id)) {
            return false;
        }
        let count = pending.entry((kind, id)).or_insert(0);
        *count = count.saturating_add(1);
        true
    }

    /// Views waiting for a flush.
    pub fn pending(&self) -> usize {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Write the waiting counters to the database. On failure they are kept
    /// for the next attempt. Returns the number of pages updated.
    pub fn flush(&self, db: &Db) -> anyhow::Result<usize> {
        let taken = std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()));
        let today = unix_day(now());
        let prune_due = {
            let mut last = self.last_prune.lock().unwrap_or_else(|e| e.into_inner());
            let due = *last != today;
            if due {
                *last = today;
            }
            due
        };
        if taken.is_empty() && !prune_due {
            return Ok(0);
        }
        let increments: Vec<Increment> = taken
            .iter()
            .map(|(&(kind, id), &count)| Increment { kind, id, count })
            .collect();
        let retention = self.retention_days;
        let result = db.write_quiet(|tx| {
            let applied = apply(tx, today, &increments)?;
            if prune_due {
                prune(tx, today, retention)?;
            }
            Ok(applied)
        });
        if result.is_err() {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            for ((kind, id), count) in taken {
                let slot = pending.entry((kind, id)).or_insert(0);
                *slot = slot.saturating_add(count);
            }
            *self.last_prune.lock().unwrap_or_else(|e| e.into_inner()) = i64::MIN;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn views(window: u64) -> Views {
        Views::new(&ViewsConfig {
            dedupe_window_secs: window,
            ..ViewsConfig::default()
        })
    }

    #[test]
    fn beacons_are_parsed_strictly() {
        assert_eq!(parse_beacon(b"g:12"), Some((ViewKind::Gallery, 12)));
        assert_eq!(parse_beacon(b"i:7\n"), Some((ViewKind::Item, 7)));
        for bad in [
            "",
            "g:",
            "g:0",
            "g:-1",
            "x:1",
            "g:1 2",
            "g:1e3",
            "i:99999999999999999999",
            "G:1",
        ] {
            assert_eq!(parse_beacon(bad.as_bytes()), None, "{bad:?}");
        }
        assert_eq!(parse_beacon(&[0xff, 0xfe]), None);
    }

    #[test]
    fn repeats_inside_the_window_count_once() {
        let v = views(100);
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        let other: IpAddr = "192.0.2.2".parse().unwrap();
        assert!(v.record_at(ip, ViewKind::Item, 1, 1_000));
        assert!(!v.record_at(ip, ViewKind::Item, 1, 1_010));
        assert!(v.record_at(other, ViewKind::Item, 1, 1_010));
        assert!(v.record_at(ip, ViewKind::Item, 2, 1_010));
        assert!(v.record_at(ip, ViewKind::Gallery, 1, 1_010));
        // The next bucket still remembers; two buckets later it forgets.
        assert!(!v.record_at(ip, ViewKind::Item, 1, 1_150));
        assert!(v.record_at(ip, ViewKind::Item, 1, 1_300));
        assert_eq!(v.pending(), 3);
    }

    #[test]
    fn a_zero_window_counts_everything() {
        let v = views(0);
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        assert!(v.record(ip, ViewKind::Item, 1));
        assert!(v.record(ip, ViewKind::Item, 1));
    }

    #[test]
    fn flushing_adds_to_counters_without_bumping_the_generation() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).unwrap();
        let g = db
            .write(|tx| {
                crate::db::galleries::create(tx, &crate::db::galleries::NewGallery::new("G"))
            })
            .unwrap();
        let before = db.generation().unwrap();
        let v = views(0);
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        v.record(ip, ViewKind::Gallery, g.id);
        v.record(ip, ViewKind::Gallery, g.id);
        v.record(ip, ViewKind::Gallery, 9_999);
        assert_eq!(v.flush(&db).unwrap(), 1);
        assert_eq!(v.pending(), 0);
        assert_eq!(db.generation().unwrap(), before);
        let count = db
            .read(|c| crate::db::galleries::get(c, g.id))
            .unwrap()
            .unwrap()
            .view_count;
        assert_eq!(count, 2);
        assert_eq!(v.flush(&db).unwrap(), 0);
    }
}
