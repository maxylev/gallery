//! The persistent job queue. Rows survive restarts; a runner claims them.

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use serde_json::{Value, json};

use super::{Listing, Page};
use crate::util::now;

text_enum! {
    pub enum JobKind {
        Search => "search",
        Similar => "similar",
        Upload => "upload",
        Enrich => "enrich",
    }
}

text_enum! {
    pub enum JobState {
        Queued => "queued",
        Running => "running",
        /// Paused at a CAPTCHA until staff continue or stop it.
        Verifying => "verifying",
        Done => "done",
        Failed => "failed",
        Cancelled => "cancelled",
    }
}

impl JobState {
    /// Whether the job will not run again.
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Job {
    pub id: i64,
    pub kind: JobKind,
    pub params: Value,
    pub state: JobState,
    pub gallery_id: Option<i64>,
    pub user_id: Option<i64>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub progress: Value,
    pub error: Option<String>,
    pub attempts: i64,
}

const COLUMNS: &str = "id, kind, params, state, gallery_id, user_id, created_at, started_at, finished_at, progress, error, attempts";

fn json_column(index: usize, text: &str) -> rusqlite::Result<Value> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, error.into())
    })
}

fn from_row(row: &Row<'_>) -> rusqlite::Result<Job> {
    let params: String = row.get(2)?;
    let progress: String = row.get(9)?;
    Ok(Job {
        id: row.get(0)?,
        kind: row.get(1)?,
        params: json_column(2, &params)?,
        state: row.get(3)?,
        gallery_id: row.get(4)?,
        user_id: row.get(5)?,
        created_at: row.get(6)?,
        started_at: row.get(7)?,
        finished_at: row.get(8)?,
        progress: json_column(9, &progress)?,
        error: row.get(10)?,
        attempts: row.get(11)?,
    })
}

#[derive(Debug, Clone)]
pub struct NewJob {
    pub kind: JobKind,
    pub params: Value,
    pub gallery_id: Option<i64>,
    pub user_id: Option<i64>,
}

impl NewJob {
    pub fn new(kind: JobKind, params: Value) -> Self {
        Self {
            kind,
            params,
            gallery_id: None,
            user_id: None,
        }
    }
}

pub fn enqueue(conn: &Connection, new: &NewJob) -> Result<Job> {
    ensure!(
        new.params.is_object(),
        "job parameters must be a JSON object"
    );
    conn.execute(
        "INSERT INTO jobs (kind, params, gallery_id, user_id, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![new.kind, serde_json::to_string(&new.params)?, new.gallery_id, new.user_id, now()],
    )?;
    get(conn, conn.last_insert_rowid())?.context("job vanished after insert")
}

pub fn get(conn: &Connection, id: i64) -> Result<Option<Job>> {
    let sql = format!("SELECT {COLUMNS} FROM jobs WHERE id = ?1");
    Ok(conn.query_row(&sql, [id], from_row).optional()?)
}

/// Whether a job of `kind` for `gallery_id` (or for no gallery) is waiting to run.
pub fn has_queued(conn: &Connection, kind: JobKind, gallery_id: Option<i64>) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM jobs WHERE kind = ?1 AND state = 'queued' AND gallery_id IS ?2)",
        params![kind, gallery_id],
        |row| row.get(0),
    )?)
}

/// Mark queued jobs of `kind` as done because their work was done another way
/// (for one gallery, or for every gallery with `None`). Returns how many.
pub fn complete_queued(conn: &Connection, kind: JobKind, gallery_id: Option<i64>) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE jobs SET state = 'done', finished_at = ?3
         WHERE kind = ?1 AND state = 'queued' AND (?2 IS NULL OR gallery_id = ?2)",
        params![kind, gallery_id, now()],
    )?)
}

/// Take the oldest queued job and mark it running. Call inside a write transaction.
pub fn claim_next(conn: &Connection) -> Result<Option<Job>> {
    let id: Option<i64> = conn
        .query_row(
            "SELECT id FROM jobs WHERE state = 'queued' ORDER BY id LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(id) = id else {
        return Ok(None);
    };
    conn.execute(
        "UPDATE jobs SET state = 'running', started_at = ?2, attempts = attempts + 1, error = NULL WHERE id = ?1",
        [id, now()],
    )?;
    get(conn, id)
}

/// Replace a job's progress report.
pub fn set_progress(conn: &Connection, id: i64, progress: &Value) -> Result<()> {
    conn.execute(
        "UPDATE jobs SET progress = ?2 WHERE id = ?1",
        params![id, serde_json::to_string(progress)?],
    )?;
    Ok(())
}

/// Move a job to `state`. Finished states record the end time and an optional error.
pub fn set_state(conn: &Connection, id: i64, state: JobState, error: Option<&str>) -> Result<()> {
    let finished = state.is_finished().then(now);
    let changed = conn.execute(
        "UPDATE jobs SET state = ?2, finished_at = ?3, error = ?4 WHERE id = ?1",
        params![
            id,
            state,
            finished,
            error.map(|e| e.chars().take(2_000).collect::<String>())
        ],
    )?;
    ensure!(changed == 1, "no job {id}");
    Ok(())
}

/// Cancel a job that has not started. Returns whether it was cancelled.
pub fn cancel_queued(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE jobs SET state = 'cancelled', finished_at = ?2 WHERE id = ?1 AND state = 'queued'",
        [id, now()],
    )? == 1)
}

/// Requeue jobs a previous process left running; call once at startup.
pub fn recover_interrupted(conn: &Connection) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE jobs SET state = 'queued', progress = ?1 WHERE state IN ('running', 'verifying')",
        [json!({"note": "restarted"}).to_string()],
    )?)
}

/// Jobs, newest first, optionally of one state.
pub fn list(conn: &Connection, state: Option<JobState>, page: Page) -> Result<Listing<Job>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM jobs WHERE (?1 IS NULL OR state = ?1) ORDER BY id DESC LIMIT ?2 OFFSET ?3"
    );
    let rows = conn
        .prepare_cached(&sql)?
        .query_map(params![state, page.fetch(), page.offset], from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Listing::new(rows, page))
}

/// Put a failed or cancelled job back in the queue with its parameters.
/// Returns whether it was requeued.
pub fn requeue(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE jobs SET state = 'queued', error = NULL, finished_at = NULL, started_at = NULL,
                progress = '{}'
         WHERE id = ?1 AND state IN ('failed', 'cancelled')",
        [id],
    )? == 1)
}

/// How many jobs are queued, running and waiting at a CAPTCHA.
pub fn active_counts(conn: &Connection) -> Result<(i64, i64, i64)> {
    let count = |state: &str| -> rusqlite::Result<i64> {
        conn.query_row(
            "SELECT count(*) FROM jobs WHERE state = ?1",
            [state],
            |row| row.get(0),
        )
    };
    Ok((count("queued")?, count("running")?, count("verifying")?))
}

/// Jobs that have not finished, oldest first.
pub fn active(conn: &Connection) -> Result<Vec<Job>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM jobs WHERE state IN ('queued', 'running', 'verifying') ORDER BY id LIMIT 200"
    );
    Ok(conn
        .prepare_cached(&sql)?
        .query_map([], from_row)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Jobs a user created since `since`, for per-day quotas.
pub fn count_since(conn: &Connection, user_id: i64, since: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT count(*) FROM jobs WHERE user_id = ?1 AND created_at >= ?2",
        [user_id, since],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testing;

    fn job(kind: JobKind) -> NewJob {
        NewJob::new(kind, json!({"query": "fox"}))
    }

    #[test]
    fn jobs_are_claimed_in_order_once() {
        let (_dir, db) = testing::open();
        let first = db
            .write_quiet(|tx| enqueue(tx, &job(JobKind::Search)))
            .unwrap();
        let second = db
            .write_quiet(|tx| enqueue(tx, &job(JobKind::Enrich)))
            .unwrap();
        assert_eq!((first.state, first.attempts), (JobState::Queued, 0));
        assert_eq!(first.params["query"], "fox");

        let claimed = db.write_quiet(|tx| claim_next(tx)).unwrap().unwrap();
        assert_eq!(
            (claimed.id, claimed.state, claimed.attempts),
            (first.id, JobState::Running, 1)
        );
        assert!(claimed.started_at.is_some());
        assert_eq!(
            db.write_quiet(|tx| claim_next(tx)).unwrap().unwrap().id,
            second.id
        );
        assert!(db.write_quiet(|tx| claim_next(tx)).unwrap().is_none());
        assert!(
            db.write_quiet(|tx| enqueue(tx, &NewJob::new(JobKind::Search, json!([]))))
                .is_err()
        );
    }

    #[test]
    fn progress_and_states_are_recorded() {
        let (_dir, db) = testing::open();
        let queued = db
            .write_quiet(|tx| enqueue(tx, &job(JobKind::Search)))
            .unwrap();
        db.write_quiet(|tx| set_progress(tx, queued.id, &json!({"saved": 3})))
            .unwrap();
        db.write_quiet(|tx| set_state(tx, queued.id, JobState::Verifying, None))
            .unwrap();
        let waiting = db.read(|c| get(c, queued.id)).unwrap().unwrap();
        assert_eq!(
            (
                waiting.state,
                waiting.progress["saved"].as_i64(),
                waiting.finished_at
            ),
            (JobState::Verifying, Some(3), None)
        );
        db.write_quiet(|tx| set_state(tx, queued.id, JobState::Failed, Some("CAPTCHA timed out")))
            .unwrap();
        let failed = db.read(|c| get(c, queued.id)).unwrap().unwrap();
        assert!(failed.finished_at.is_some());
        assert_eq!(failed.error.as_deref(), Some("CAPTCHA timed out"));
        assert!(
            db.write_quiet(|tx| set_state(tx, 999, JobState::Done, None))
                .is_err()
        );
    }

    #[test]
    fn restarts_requeue_unfinished_jobs_and_queued_jobs_can_be_cancelled() {
        let (_dir, db) = testing::open();
        let a = db
            .write_quiet(|tx| enqueue(tx, &job(JobKind::Search)))
            .unwrap();
        let b = db
            .write_quiet(|tx| enqueue(tx, &job(JobKind::Search)))
            .unwrap();
        db.write_quiet(|tx| claim_next(tx)).unwrap();
        assert!(
            !db.write_quiet(|tx| cancel_queued(tx, a.id)).unwrap(),
            "a running job is not cancelled here"
        );
        assert!(db.write_quiet(|tx| cancel_queued(tx, b.id)).unwrap());
        assert_eq!(db.write_quiet(|tx| recover_interrupted(tx)).unwrap(), 1);
        let again = db.write_quiet(|tx| claim_next(tx)).unwrap().unwrap();
        assert_eq!((again.id, again.attempts), (a.id, 2));
    }

    #[test]
    fn listing_filters_by_state_and_counts_per_user() {
        let (_dir, db) = testing::open();
        db.write_quiet(|tx| {
            tx.execute("INSERT INTO users (name, password_hash, role, created_at) VALUES ('u', 'x', 'admin', 0)", [])?;
            Ok(())
        })
        .unwrap();
        let user = db
            .read(|c| Ok(c.query_row("SELECT id FROM users", [], |r| r.get::<_, i64>(0))?))
            .unwrap();
        for _ in 0..3 {
            db.write_quiet(|tx| {
                enqueue(
                    tx,
                    &NewJob {
                        user_id: Some(user),
                        ..job(JobKind::Search)
                    },
                )
            })
            .unwrap();
        }
        db.write_quiet(|tx| claim_next(tx)).unwrap();
        let queued = db
            .read(|c| list(c, Some(JobState::Queued), Page::first(10)))
            .unwrap();
        assert_eq!(queued.items.len(), 2);
        assert!(queued.items[0].id > queued.items[1].id, "newest first");
        let page = db.read(|c| list(c, None, Page::first(2))).unwrap();
        assert!(page.has_more);
        assert_eq!(db.read(|c| count_since(c, user, 0)).unwrap(), 3);
        assert_eq!(db.read(|c| count_since(c, user, now() + 10)).unwrap(), 0);
        assert!(JobState::Done.is_finished() && !JobState::Verifying.is_finished());
    }
}
