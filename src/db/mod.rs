//! SQLite storage: one writer connection, a small pool of readers, typed queries.
//!
//! The database lives in `<data_dir>/yandex.db` in WAL mode. Reads never block
//! the writer. Every [`Db::write`] runs in an `IMMEDIATE` transaction and bumps
//! the content [`generation`](Db::generation), which response caches use to
//! invalidate themselves. State that is not site content (sessions, jobs, view
//! counters) is written with [`Db::write_quiet`], which leaves the generation
//! alone.

/// An enum stored as lowercase text, with serde, `FromStr`, and SQL support.
macro_rules! text_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident { $($(#[$vmeta:meta])* $variant:ident => $text:literal),+ $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
        $vis enum $name {
            $($(#[$vmeta])* #[serde(rename = $text)] $variant),+
        }

        impl $name {
            /// The stored text.
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl std::str::FromStr for $name {
            type Err = anyhow::Error;

            fn from_str(text: &str) -> anyhow::Result<Self> {
                match text {
                    $($text => Ok(Self::$variant),)+
                    _ => anyhow::bail!(
                        "invalid {}: {text:?} (expected one of {})",
                        stringify!($name),
                        [$($text),+].join(", ")
                    ),
                }
            }
        }

        impl rusqlite::types::ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
                Ok(self.as_str().into())
            }
        }

        impl rusqlite::types::FromSql for $name {
            fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
                let text = value.as_str()?;
                text.parse().map_err(|error: anyhow::Error| {
                    rusqlite::types::FromSqlError::Other(error.into())
                })
            }
        }
    };
}

pub mod ai;
mod fts;
pub mod galleries;
pub mod images;
pub mod items;
pub mod jobs;
pub mod sitemap;
pub mod tags;
pub mod users;
pub mod views;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};

/// The database file inside the data directory.
pub const DB_FILE: &str = "yandex.db";

/// Each migration upgrades the schema by one version; index 0 is version 1.
const MIGRATIONS: &[&str] = &[
    include_str!("schema.sql"),
    include_str!("schema_2.sql"),
    include_str!("schema_3.sql"),
];
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);
/// Read connections kept open between uses.
const IDLE_READERS: usize = 4;

/// A page of a listing: a bounded offset window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Page {
    pub offset: u32,
    pub limit: u32,
}

impl Page {
    /// The largest number of rows a page may hold.
    pub const MAX_LIMIT: u32 = 200;
    /// The deepest offset a listing will skip to, bounding query cost.
    pub const MAX_OFFSET: u32 = 100_000;

    /// A window of `limit` rows after skipping `offset`, both clamped.
    pub fn new(offset: u32, limit: u32) -> Self {
        Self {
            offset: offset.min(Self::MAX_OFFSET),
            limit: limit.clamp(1, Self::MAX_LIMIT),
        }
    }

    /// The `number`-th (1-based) page of `per_page` rows.
    pub fn numbered(number: u32, per_page: u32) -> Self {
        let per_page = per_page.clamp(1, Self::MAX_LIMIT);
        Self::new(
            number.max(1).saturating_sub(1).saturating_mul(per_page),
            per_page,
        )
    }

    /// The first `limit` rows.
    pub fn first(limit: u32) -> Self {
        Self::new(0, limit)
    }

    /// Rows to request so that [`Listing::new`] can tell whether more exist.
    pub(crate) fn fetch(self) -> i64 {
        i64::from(self.limit) + 1
    }
}

/// One page of results.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Listing<T> {
    pub items: Vec<T>,
    /// Whether rows exist beyond this page.
    pub has_more: bool,
}

impl<T> Listing<T> {
    /// Trim `rows` (fetched with [`Page::fetch`]) to the page size.
    pub(crate) fn new(mut rows: Vec<T>, page: Page) -> Self {
        let has_more = rows.len() > page.limit as usize;
        rows.truncate(page.limit as usize);
        Self {
            items: rows,
            has_more,
        }
    }
}

/// Whether `error` is a violated `UNIQUE` or primary-key constraint.
pub fn is_unique_violation(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(failure, _))
                if failure.code == rusqlite::ErrorCode::ConstraintViolation
                    && matches!(
                        failure.extended_code,
                        rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                            | rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
                    )
        )
    })
}

/// A handle to the database. Cloning is cheap; clones share the connections.
#[derive(Clone)]
pub struct Db {
    inner: Arc<Inner>,
}

struct Inner {
    dir: PathBuf,
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Connection>>,
    /// Watches `PRAGMA data_version`, which only counts other connections' commits.
    watcher: Mutex<Connection>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db").field("dir", &self.inner.dir).finish()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic inside a closure rolls its transaction back and leaves the
    // connection usable, so a poisoned lock carries no corrupt state.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Db {
    /// Open (creating and migrating if needed) the database in `dir`.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir)
            .with_context(|| format!("create data directory {}", dir.display()))?;
        let path = dir.join(DB_FILE);
        let mut writer = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("open database {}", path.display()))?;
        configure(&writer)?;
        let mode: String =
            writer.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        ensure!(
            mode.eq_ignore_ascii_case("wal"),
            "the database at {} could not enter WAL mode (it reports {mode})",
            path.display()
        );
        writer.pragma_update(None, "synchronous", "NORMAL")?;
        migrate(&mut writer)?;
        let watcher = open_reader(&path)?;
        Ok(Self {
            inner: Arc::new(Inner {
                dir: dir.to_owned(),
                writer: Mutex::new(writer),
                readers: Mutex::new(Vec::new()),
                watcher: Mutex::new(watcher),
            }),
        })
    }

    /// The data directory this database lives in.
    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    /// Run `f` on a read-only connection, inside one consistent snapshot.
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let pooled = lock(&self.inner.readers).pop();
        let conn = match pooled {
            Some(conn) => conn,
            None => open_reader(&self.inner.dir.join(DB_FILE))?,
        };
        let result = (|| {
            let snapshot = conn.unchecked_transaction()?;
            f(&snapshot)
        })();
        // A connection whose snapshot could not be closed is dropped, not reused.
        if conn.is_autocommit() {
            let mut idle = lock(&self.inner.readers);
            if idle.len() < IDLE_READERS {
                idle.push(conn);
            }
        }
        result
    }

    /// Run `f` in an `IMMEDIATE` transaction and bump the content generation.
    /// An error rolls everything back.
    pub fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        self.write_with(true, f)
    }

    /// Like [`Db::write`] for state that is not site content (sessions, jobs,
    /// view counters): the content generation is left alone.
    pub fn write_quiet<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        self.write_with(false, f)
    }

    fn write_with<T>(
        &self,
        bump: bool,
        f: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut conn = lock(&self.inner.writer);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = f(&tx)?;
        if bump {
            tx.execute(
                "UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'generation'",
                [],
            )?;
        }
        tx.commit()?;
        Ok(value)
    }

    /// The content generation: it changes whenever [`Db::write`] commits, from any process.
    pub fn generation(&self) -> Result<u64> {
        let text: String = self.read(|conn| {
            Ok(conn.query_row(
                "SELECT value FROM meta WHERE key = 'generation'",
                [],
                |row| row.get(0),
            )?)
        })?;
        text.parse().context("corrupt content generation")
    }

    /// SQLite's `data_version`: it differs between two calls when a connection
    /// other than the watcher's (this process's or another's) committed in between.
    pub fn data_version(&self) -> Result<i64> {
        let conn = lock(&self.inner.watcher);
        Ok(conn.query_row("PRAGMA data_version", [], |row| row.get(0))?)
    }

    /// The applied schema version.
    pub fn schema_version(&self) -> Result<usize> {
        self.read(schema_version)
    }
}

fn configure(conn: &Connection) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(())
}

fn open_reader(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open database {} for reading", path.display()))?;
    configure(&conn)?;
    conn.pragma_update(None, "query_only", true)?;
    Ok(conn)
}

fn schema_version(conn: &Connection) -> Result<usize> {
    let has_meta: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
        [],
        |row| row.get(0),
    )?;
    if !has_meta {
        return Ok(0);
    }
    let version: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    version
        .map_or(Ok(0), |text| text.parse())
        .context("corrupt schema version")
}

/// Apply the migrations the database has not seen, each in its own transaction.
fn migrate(conn: &mut Connection) -> Result<()> {
    loop {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Read inside the lock, so a concurrent opener cannot apply a step twice.
        let version = schema_version(&tx)?;
        ensure!(
            version <= MIGRATIONS.len(),
            "the database has schema version {version}, but this program only understands up to {}; upgrade the program",
            MIGRATIONS.len()
        );
        let Some(sql) = MIGRATIONS.get(version) else {
            return Ok(());
        };
        tx.execute_batch(sql)
            .with_context(|| format!("apply migration {}", version + 1))?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [(version + 1).to_string()],
        )?;
        tx.commit()?;
    }
}

/// Clean optional free text: trimmed, control characters removed, capped, and
/// `None` when nothing is left.
pub(crate) fn clean_text(text: &str, max_chars: usize) -> Option<String> {
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
        .collect();
    let cleaned: String = cleaned.trim().chars().take(max_chars).collect();
    let cleaned = cleaned.trim_end().to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A database in a fresh temporary directory, which lives as long as the guard.
    pub(crate) fn open() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).unwrap();
        (dir, db)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_creates_a_migrated_wal_database_and_reopens_it() {
        let (dir, db) = testing::open();
        assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len());
        let (mode, keys): (String, i64) = db
            .read(|c| {
                Ok((
                    c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?,
                    c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!((mode.as_str(), keys), ("wal", 1));
        let writer_settings: (i64, i64) = db
            .write_quiet(|tx| {
                Ok((
                    tx.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?,
                    tx.query_row("PRAGMA synchronous", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        // NORMAL (1) is safe in WAL mode and avoids an fsync per commit.
        assert_eq!(writer_settings, (1, 1));
        drop(db);
        let again = Db::open(dir.path()).unwrap();
        assert_eq!(again.schema_version().unwrap(), MIGRATIONS.len());
    }

    #[test]
    fn a_database_from_a_newer_program_is_refused() {
        let (dir, db) = testing::open();
        db.write_quiet(|tx| {
            tx.execute(
                "UPDATE meta SET value = '99' WHERE key = 'schema_version'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        drop(db);
        let error = Db::open(dir.path()).unwrap_err();
        assert!(format!("{error:#}").contains("version 99"), "{error:#}");
    }

    #[test]
    fn writes_bump_the_generation_and_quiet_writes_do_not() {
        let (_dir, db) = testing::open();
        let start = db.generation().unwrap();
        db.write(|_| Ok(())).unwrap();
        assert_eq!(db.generation().unwrap(), start + 1);
        db.write_quiet(|_| Ok(())).unwrap();
        assert_eq!(db.generation().unwrap(), start + 1);
        // A failed write rolls back, including its generation bump.
        let failed: Result<()> = db.write(|_| anyhow::bail!("nope"));
        assert!(failed.is_err());
        assert_eq!(db.generation().unwrap(), start + 1);
    }

    #[test]
    fn data_version_reports_commits_by_other_connections() {
        let (dir, db) = testing::open();
        let before = db.data_version().unwrap();
        assert_eq!(db.data_version().unwrap(), before);
        db.write(|_| Ok(())).unwrap();
        assert_ne!(db.data_version().unwrap(), before);
        // A second handle (as another process would be) is seen too.
        let before = db.data_version().unwrap();
        Db::open(dir.path()).unwrap().write(|_| Ok(())).unwrap();
        assert_ne!(db.data_version().unwrap(), before);
    }

    #[test]
    fn readers_are_read_only_and_pooled() {
        let (_dir, db) = testing::open();
        let error = db
            .read(|c| Ok(c.execute("DELETE FROM meta", [])?))
            .unwrap_err();
        assert!(
            format!("{error:#}").to_lowercase().contains("readonly"),
            "{error:#}"
        );
        for _ in 0..3 {
            db.read(|_| Ok(())).unwrap();
        }
        assert_eq!(lock(&db.inner.readers).len(), 1);
    }

    #[test]
    fn readers_see_a_consistent_snapshot_and_new_commits() {
        let (_dir, db) = testing::open();
        db.write(|tx| {
            tx.execute("INSERT INTO meta VALUES ('probe', '1')", [])?;
            Ok(())
        })
        .unwrap();
        let seen: String = db
            .read(
                |c| Ok(c.query_row("SELECT value FROM meta WHERE key='probe'", [], |r| r.get(0))?),
            )
            .unwrap();
        assert_eq!(seen, "1");
    }

    #[test]
    fn unique_violations_are_recognized() {
        let (_dir, db) = testing::open();
        let error = db
            .write(|tx| {
                tx.execute("INSERT INTO meta VALUES ('dup', '1')", [])?;
                tx.execute("INSERT INTO meta VALUES ('dup', '2')", [])?;
                Ok(())
            })
            .unwrap_err();
        assert!(is_unique_violation(&error));
        assert!(!is_unique_violation(&anyhow::anyhow!("other")));
    }

    #[test]
    fn pages_are_clamped_and_listings_report_more() {
        assert_eq!(
            Page::numbered(3, 10),
            Page {
                offset: 20,
                limit: 10
            }
        );
        assert_eq!(Page::numbered(0, 10).offset, 0);
        assert_eq!(Page::numbered(u32::MAX, 200).offset, Page::MAX_OFFSET);
        assert_eq!(Page::new(0, 10_000).limit, Page::MAX_LIMIT);
        let page = Page::first(2);
        let listing = Listing::new(vec![1, 2, 3], page);
        assert_eq!((listing.items, listing.has_more), (vec![1, 2], true));
        assert!(!Listing::new(vec![1, 2], page).has_more);
    }

    #[test]
    fn free_text_is_cleaned_and_capped() {
        assert_eq!(clean_text("  a\u{0}b \n", 10).as_deref(), Some("ab"));
        assert_eq!(clean_text("abcdef", 3).as_deref(), Some("abc"));
        assert_eq!(clean_text("ab  cd", 3).as_deref(), Some("ab"));
        assert_eq!(clean_text(" \t ", 3), None);
    }
}
