//! View counters: batched increments, daily buckets and trending rankings.

use anyhow::Result;
use rusqlite::{Connection, params, params_from_iter, types::Value};

use super::{Db, Listing, Page, items::PublicItem};
use crate::util::{now, unix_day};

text_enum! {
    /// What a view counter belongs to.
    pub enum ViewKind {
        /// A gallery page.
        Gallery => "g",
        /// An image page.
        Item => "i",
    }
}

/// Views counted for one page since the last flush.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Increment {
    pub kind: ViewKind,
    pub id: i64,
    pub count: u32,
}

/// Add a batch of views to the lifetime counters and to the daily bucket of
/// `day`. Counters of deleted pages are skipped. Returns how many increments applied.
pub fn apply(conn: &Connection, day: i64, increments: &[Increment]) -> Result<usize> {
    let mut applied = 0;
    for increment in increments {
        let table = match increment.kind {
            ViewKind::Gallery => "galleries",
            ViewKind::Item => "items",
        };
        let updated = conn
            .prepare_cached(&format!(
                "UPDATE {table} SET view_count = view_count + ?2 WHERE id = ?1"
            ))?
            .execute(params![increment.id, increment.count])?;
        if updated == 0 {
            continue;
        }
        conn.prepare_cached(
            "INSERT INTO views_daily (kind, id, day, count) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (kind, id, day) DO UPDATE SET count = count + excluded.count",
        )?
        .execute(params![increment.kind, increment.id, day, increment.count])?;
        applied += 1;
    }
    Ok(applied)
}

/// [`apply`] for today in one transaction that leaves the content generation alone.
pub fn flush(db: &Db, increments: &[Increment]) -> Result<usize> {
    let day = unix_day(now());
    db.write_quiet(|tx| apply(tx, day, increments))
}

/// Delete daily buckets older than `retention_days` days. Returns how many rows went.
pub fn prune(conn: &Connection, today: i64, retention_days: u32) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM views_daily WHERE day < ?1",
        [today - i64::from(retention_days)],
    )?)
}

/// Drop the daily buckets of a gallery and its items before they are deleted.
pub(crate) fn forget_gallery(conn: &Connection, gallery_id: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM views_daily WHERE kind = 'g' AND id = ?1",
        [gallery_id],
    )?;
    conn.execute(
        "DELETE FROM views_daily WHERE kind = 'i' AND id IN (SELECT id FROM items WHERE gallery_id = ?1)",
        [gallery_id],
    )?;
    Ok(())
}

/// Public items with the most views since `since_day` (inclusive), best first.
pub fn trending_items(
    conn: &Connection,
    since_day: i64,
    page: Page,
) -> Result<Listing<PublicItem>> {
    let sql = format!(
        "{} JOIN views_daily v ON v.id = i.id
         WHERE v.kind = 'i' AND v.day >= ?1 AND i.status = 'keep' AND g.status = 'public'
         GROUP BY i.id ORDER BY sum(v.count) DESC, i.id DESC LIMIT ?2 OFFSET ?3",
        PublicItem::select()
    );
    let values = [
        Value::Integer(since_day),
        Value::Integer(page.fetch()),
        Value::Integer(i64::from(page.offset)),
    ];
    let rows = conn
        .prepare_cached(&sql)?
        .query_map(params_from_iter(values), PublicItem::from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Listing::new(rows, page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{galleries::tests::make, items::tests::add_item, testing};

    fn lifetime(db: &Db, table: &str, id: i64) -> i64 {
        db.read(|c| {
            Ok(c.query_row(
                &format!("SELECT view_count FROM {table} WHERE id = ?1"),
                [id],
                |r| r.get(0),
            )?)
        })
        .unwrap()
    }

    fn daily(db: &Db, kind: &str, id: i64) -> Vec<(i64, i64)> {
        db.read(|c| {
            Ok(c.prepare(
                "SELECT day, count FROM views_daily WHERE kind = ?1 AND id = ?2 ORDER BY day",
            )?
            .query_map(params![kind, id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap()
    }

    #[test]
    fn batches_update_counters_and_daily_buckets_in_one_transaction() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let item = add_item(&db, &g, "a");
        let batch = [
            Increment {
                kind: ViewKind::Gallery,
                id: g.id,
                count: 3,
            },
            Increment {
                kind: ViewKind::Item,
                id: item.item.id,
                count: 2,
            },
            Increment {
                kind: ViewKind::Item,
                id: 999,
                count: 5,
            },
        ];
        let generation = db.generation().unwrap();
        assert_eq!(
            db.write_quiet(|tx| apply(tx, 100, &batch)).unwrap(),
            2,
            "deleted pages are skipped"
        );
        db.write_quiet(|tx| apply(tx, 100, &batch[..1])).unwrap();
        db.write_quiet(|tx| apply(tx, 101, &batch[..1])).unwrap();
        assert_eq!(lifetime(&db, "galleries", g.id), 9);
        assert_eq!(lifetime(&db, "items", item.item.id), 2);
        assert_eq!(daily(&db, "g", g.id), [(100, 6), (101, 3)]);
        assert_eq!(daily(&db, "i", item.item.id), [(100, 2)]);
        assert!(daily(&db, "i", 999).is_empty());
        assert_eq!(
            db.generation().unwrap(),
            generation,
            "view counts do not invalidate content caches"
        );
        assert_eq!(flush(&db, &batch[..1]).unwrap(), 1);
        assert_eq!(lifetime(&db, "galleries", g.id), 12);
    }

    #[test]
    fn old_buckets_are_pruned() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        for day in [10, 50, 99, 100] {
            db.write_quiet(|tx| {
                apply(
                    tx,
                    day,
                    &[Increment {
                        kind: ViewKind::Gallery,
                        id: g.id,
                        count: 1,
                    }],
                )
            })
            .unwrap();
        }
        assert_eq!(db.write_quiet(|tx| prune(tx, 100, 30)).unwrap(), 2);
        assert_eq!(
            daily(&db, "g", g.id)
                .iter()
                .map(|d| d.0)
                .collect::<Vec<_>>(),
            [99, 100]
        );
        assert_eq!(
            lifetime(&db, "galleries", g.id),
            4,
            "lifetime totals are kept"
        );
    }

    #[test]
    fn trending_items_rank_recent_public_views() {
        let (_dir, db) = testing::open();
        let g = make(&db, "G");
        let a = add_item(&db, &g, "a");
        let b = add_item(&db, &g, "b");
        let c = add_item(&db, &g, "c");
        let bump = |item: &crate::db::items::ItemView, day, count| {
            let increment = Increment {
                kind: ViewKind::Item,
                id: item.item.id,
                count,
            };
            db.write_quiet(|tx| apply(tx, day, &[increment])).unwrap();
        };
        bump(&a, 100, 2);
        bump(&b, 99, 9);
        bump(&c, 50, 99);
        let trending = db.read(|c| trending_items(c, 95, Page::first(10))).unwrap();
        let ids: Vec<i64> = trending.items.iter().map(|i| i.view.item.id).collect();
        assert_eq!(ids, [b.item.id, a.item.id]);
    }
}
