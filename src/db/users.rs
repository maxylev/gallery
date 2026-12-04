//! Staff accounts, permission policies, login sessions and API tokens.
//!
//! Passwords are stored as Argon2id PHC strings. Session and API tokens are
//! random 256-bit values; only their SHA-256 is stored.

use std::{collections::BTreeSet, sync::LazyLock};

use anyhow::{Context, Result, bail, ensure};
use argon2::{
    Argon2,
    password_hash::{PasswordHasher, PasswordVerifier},
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use super::{galleries::Gallery, is_unique_violation};
use crate::util::{now, random_hex, sha256};

text_enum! {
    pub enum Role {
        /// Everything, including users and tokens.
        Admin => "admin",
        /// What the user's [`Policy`] allows.
        Moderator => "moderator",
    }
}

text_enum! {
    /// Something staff can do.
    pub enum Action {
        Create => "create",
        Collect => "collect",
        Upload => "upload",
        Edit => "edit",
        Move => "move",
        Delete => "delete",
        Export => "export",
        Jobs => "jobs",
    }
}

/// Which galleries a moderator may act on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GalleryScope {
    /// Galleries the user owns.
    #[default]
    Own,
    All,
    /// Galleries with these slugs.
    Only(Vec<String>),
}

/// What a moderator may do; stored as JSON in `users.permissions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub actions: BTreeSet<Action>,
    pub galleries: GalleryScope,
    /// Items added before this time (unix seconds) cannot be edited, moved or deleted.
    pub added_after: Option<i64>,
    /// Items added at or after this time cannot be edited, moved or deleted.
    pub added_before: Option<i64>,
    /// Collection jobs the user may start per UTC day.
    pub max_jobs_per_day: Option<u32>,
}

impl Policy {
    pub fn allows(&self, action: Action) -> bool {
        self.actions.contains(&action)
    }

    /// Whether `gallery` is in scope for a user with this id.
    pub fn covers(&self, user_id: i64, gallery: &Gallery) -> bool {
        match &self.galleries {
            GalleryScope::Own => gallery.owner_id == Some(user_id),
            GalleryScope::All => true,
            GalleryScope::Only(slugs) => slugs.contains(&gallery.slug),
        }
    }

    /// Whether an item added at `added_at` may be changed.
    pub fn covers_added_at(&self, added_at: i64) -> bool {
        self.added_after.is_none_or(|after| added_at >= after)
            && self.added_before.is_none_or(|before| added_at < before)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub role: Role,
    pub policy: Policy,
    pub disabled: bool,
    pub created_at: i64,
}

impl User {
    const COLUMNS: &'static str = "u.id, u.name, u.role, u.permissions, u.disabled, u.created_at";

    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let permissions: String = row.get(3)?;
        let policy = serde_json::from_str(&permissions).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, error.into())
        })?;
        Ok(Self {
            id: row.get(0)?,
            name: row.get(1)?,
            role: row.get(2)?,
            policy,
            disabled: row.get(4)?,
            created_at: row.get(5)?,
        })
    }

    /// Whether the user may perform `action` at all.
    pub fn can(&self, action: Action) -> bool {
        !self.disabled && (self.role == Role::Admin || self.policy.allows(action))
    }

    /// Whether the user may act on `gallery`.
    pub fn can_access(&self, gallery: &Gallery) -> bool {
        !self.disabled && (self.role == Role::Admin || self.policy.covers(self.id, gallery))
    }

    /// Whether the user may change an item of `gallery` that was added at `added_at`.
    pub fn can_change_item(&self, action: Action, gallery: &Gallery, added_at: i64) -> bool {
        self.can(action)
            && self.can_access(gallery)
            && (self.role == Role::Admin || self.policy.covers_added_at(added_at))
    }
}

const MIN_PASSWORD_CHARS: usize = 8;
const MAX_PASSWORD_BYTES: usize = 512;

/// Hash a password as an Argon2id PHC string.
pub fn hash_password(password: &str) -> Result<String> {
    ensure!(
        password.chars().count() >= MIN_PASSWORD_CHARS,
        "the password must have at least {MIN_PASSWORD_CHARS} characters"
    );
    ensure!(
        password.len() <= MAX_PASSWORD_BYTES,
        "the password must have at most {MAX_PASSWORD_BYTES} bytes"
    );
    let hash = Argon2::default()
        .hash_password(password.as_bytes())
        .map_err(|error| anyhow::anyhow!("hash the password: {error}"))?;
    Ok(hash.to_string())
}

/// Whether `password` matches the PHC string `hash`. A malformed hash never matches.
pub fn verify_password(password: &str, hash: &str) -> bool {
    Argon2::default()
        .verify_password(password.as_bytes(), hash)
        .is_ok()
}

/// A hash to verify against when the user does not exist, so that a login
/// attempt takes about as long either way.
static DUMMY_HASH: LazyLock<String> =
    LazyLock::new(|| hash_password("not-a-real-password").unwrap_or_default());

const NAME_MAX_CHARS: usize = 64;

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        (1..=NAME_MAX_CHARS).contains(&name.chars().count())
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '@')),
        "a user name has 1–{NAME_MAX_CHARS} letters, digits, '.', '_', '-' or '@'"
    );
    Ok(())
}

#[derive(Debug, Clone)]
pub struct NewUser {
    pub name: String,
    /// An Argon2 PHC string from [`hash_password`].
    pub password_hash: String,
    pub role: Role,
    pub policy: Policy,
}

pub fn create(conn: &Connection, new: &NewUser) -> Result<User> {
    validate_name(&new.name)?;
    ensure!(
        new.password_hash.starts_with("$argon2id$"),
        "the password must be hashed with Argon2id"
    );
    let inserted = conn.execute(
        "INSERT INTO users (name, password_hash, role, permissions, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            new.name,
            new.password_hash,
            new.role,
            serde_json::to_string(&new.policy)?,
            now()
        ],
    );
    match inserted.map_err(anyhow::Error::from) {
        Ok(_) => {}
        Err(error) if is_unique_violation(&error) => {
            bail!("the user {:?} already exists", new.name)
        }
        Err(error) => return Err(error),
    }
    get(conn, conn.last_insert_rowid())?.context("user vanished after insert")
}

pub fn get(conn: &Connection, id: i64) -> Result<Option<User>> {
    let sql = format!("SELECT {} FROM users u WHERE u.id = ?1", User::COLUMNS);
    Ok(conn.query_row(&sql, [id], User::from_row).optional()?)
}

/// Names are case-insensitive.
pub fn get_by_name(conn: &Connection, name: &str) -> Result<Option<User>> {
    let sql = format!("SELECT {} FROM users u WHERE u.name = ?1", User::COLUMNS);
    Ok(conn.query_row(&sql, [name], User::from_row).optional()?)
}

pub fn list(conn: &Connection) -> Result<Vec<User>> {
    let sql = format!("SELECT {} FROM users u ORDER BY u.name", User::COLUMNS);
    Ok(conn
        .prepare(&sql)?
        .query_map([], User::from_row)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Check a login. The user must exist, be enabled and know the password.
pub fn authenticate(conn: &Connection, name: &str, password: &str) -> Result<Option<User>> {
    let stored: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, password_hash FROM users WHERE name = ?1 AND disabled = 0",
            [name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((id, hash)) = stored else {
        verify_password(password, &DUMMY_HASH);
        return Ok(None);
    };
    if !verify_password(password, &hash) {
        return Ok(None);
    }
    get(conn, id)
}

#[derive(Debug, Clone, Default)]
pub struct UserPatch {
    pub password_hash: Option<String>,
    pub role: Option<Role>,
    pub policy: Option<Policy>,
    pub disabled: Option<bool>,
}

/// Apply `patch`. Changing a password or disabling the user ends their sessions.
pub fn update(conn: &Connection, id: i64, patch: &UserPatch) -> Result<Option<User>> {
    let Some(current) = get(conn, id)? else {
        return Ok(None);
    };
    if let Some(hash) = &patch.password_hash {
        ensure!(
            hash.starts_with("$argon2id$"),
            "the password must be hashed with Argon2id"
        );
        conn.execute(
            "UPDATE users SET password_hash = ?2 WHERE id = ?1",
            params![id, hash],
        )?;
        delete_user_sessions(conn, id)?;
    }
    let disabled = patch.disabled.unwrap_or(current.disabled);
    conn.execute(
        "UPDATE users SET role = ?2, permissions = ?3, disabled = ?4 WHERE id = ?1",
        params![
            id,
            patch.role.unwrap_or(current.role),
            serde_json::to_string(patch.policy.as_ref().unwrap_or(&current.policy))?,
            disabled
        ],
    )?;
    if disabled {
        delete_user_sessions(conn, id)?;
    }
    get(conn, id)
}

/// Delete a user with their sessions and tokens. Their galleries stay, unowned.
pub fn remove(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.execute("DELETE FROM users WHERE id = ?1", [id])? == 1)
}

/// A freshly created login session; `token` is shown (set as a cookie) once.
#[derive(Debug, Clone)]
pub struct NewSession {
    pub token: String,
    pub csrf: String,
    pub expires_at: i64,
}

pub fn create_session(
    conn: &Connection,
    user_id: i64,
    ttl_secs: i64,
    ip: Option<&str>,
    user_agent: Option<&str>,
) -> Result<NewSession> {
    let token = random_hex()?;
    let csrf = random_hex()?;
    let created = now();
    let expires_at = created.saturating_add(ttl_secs);
    conn.execute(
        "INSERT INTO sessions (token_hash, user_id, csrf, created_at, expires_at, ip, user_agent)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            sha256(&token).as_slice(),
            user_id,
            csrf,
            created,
            expires_at,
            ip.map(|ip| ip.chars().take(64).collect::<String>()),
            user_agent.map(|ua| ua.chars().take(300).collect::<String>()),
        ],
    )?;
    Ok(NewSession {
        token,
        csrf,
        expires_at,
    })
}

#[derive(Debug, Clone)]
pub struct Session {
    pub user: User,
    pub csrf: String,
    pub created_at: i64,
    pub expires_at: i64,
}

/// The live session for a cookie token, if it exists, has not expired, and its user is enabled.
pub fn session(conn: &Connection, token: &str) -> Result<Option<Session>> {
    let sql = format!(
        "SELECT {}, s.csrf, s.expires_at, s.created_at FROM sessions s JOIN users u ON u.id = s.user_id
         WHERE s.token_hash = ?1 AND s.expires_at > ?2 AND u.disabled = 0",
        User::COLUMNS
    );
    Ok(conn
        .query_row(&sql, params![sha256(token).as_slice(), now()], |row| {
            Ok(Session {
                user: User::from_row(row)?,
                csrf: row.get(6)?,
                expires_at: row.get(7)?,
                created_at: row.get(8)?,
            })
        })
        .optional()?)
}

/// Slide a session's idle expiry forward: it now expires `idle_secs` from now, but
/// never later than `absolute_secs` after it was created.
pub fn touch_session(
    conn: &Connection,
    token: &str,
    idle_secs: i64,
    absolute_secs: i64,
) -> Result<()> {
    conn.execute(
        "UPDATE sessions SET expires_at = MIN(?2 + ?3, created_at + ?4) WHERE token_hash = ?1",
        params![sha256(token).as_slice(), now(), idle_secs, absolute_secs],
    )?;
    Ok(())
}

pub fn delete_session(conn: &Connection, token: &str) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM sessions WHERE token_hash = ?1",
        [sha256(token).as_slice()],
    )? == 1)
}

pub fn delete_user_sessions(conn: &Connection, user_id: i64) -> Result<usize> {
    Ok(conn.execute("DELETE FROM sessions WHERE user_id = ?1", [user_id])?)
}

/// Delete expired sessions; returns how many.
pub fn purge_expired_sessions(conn: &Connection) -> Result<usize> {
    Ok(conn.execute("DELETE FROM sessions WHERE expires_at <= ?1", [now()])?)
}

/// API tokens look like this, so they are recognizable in leaks and scanners.
const TOKEN_PREFIX: &str = "yxt_";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApiToken {
    pub id: i64,
    pub user_id: i64,
    pub user_name: String,
    pub name: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub expires_at: Option<i64>,
}

/// Create an API token for a user. The secret is returned once and never stored.
pub fn create_token(
    conn: &Connection,
    user_id: i64,
    name: &str,
    expires_at: Option<i64>,
) -> Result<(ApiToken, String)> {
    let name = super::clean_text(name, 100).context("a token needs a name")?;
    let secret = format!("{TOKEN_PREFIX}{}", random_hex()?);
    conn.execute(
        "INSERT INTO api_tokens (token_hash, user_id, name, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![sha256(&secret).as_slice(), user_id, name, now(), expires_at],
    )?;
    let token =
        token_by_id(conn, conn.last_insert_rowid())?.context("token vanished after insert")?;
    Ok((token, secret))
}

const TOKEN_COLUMNS: &str =
    "t.id, t.user_id, u.name, t.name, t.created_at, t.last_used_at, t.expires_at";

fn token_from_row(row: &Row<'_>) -> rusqlite::Result<ApiToken> {
    Ok(ApiToken {
        id: row.get(0)?,
        user_id: row.get(1)?,
        user_name: row.get(2)?,
        name: row.get(3)?,
        created_at: row.get(4)?,
        last_used_at: row.get(5)?,
        expires_at: row.get(6)?,
    })
}

fn token_by_id(conn: &Connection, id: i64) -> Result<Option<ApiToken>> {
    let sql = format!(
        "SELECT {TOKEN_COLUMNS} FROM api_tokens t JOIN users u ON u.id = t.user_id WHERE t.id = ?1"
    );
    Ok(conn.query_row(&sql, [id], token_from_row).optional()?)
}

/// API tokens, optionally of one user, oldest first.
pub fn list_tokens(conn: &Connection, user_id: Option<i64>) -> Result<Vec<ApiToken>> {
    let sql = format!(
        "SELECT {TOKEN_COLUMNS} FROM api_tokens t JOIN users u ON u.id = t.user_id
         WHERE (?1 IS NULL OR t.user_id = ?1) ORDER BY t.id"
    );
    Ok(conn
        .prepare(&sql)?
        .query_map([user_id], token_from_row)?
        .collect::<rusqlite::Result<_>>()?)
}

/// The enabled user a bearer token belongs to, with the token's id, unless it expired.
pub fn authenticate_token(conn: &Connection, secret: &str) -> Result<Option<(User, i64)>> {
    if !secret.starts_with(TOKEN_PREFIX) {
        return Ok(None);
    }
    let sql = format!(
        "SELECT {}, t.id FROM api_tokens t JOIN users u ON u.id = t.user_id
         WHERE t.token_hash = ?1 AND (t.expires_at IS NULL OR t.expires_at > ?2) AND u.disabled = 0",
        User::COLUMNS
    );
    Ok(conn
        .query_row(&sql, params![sha256(secret).as_slice(), now()], |row| {
            Ok((User::from_row(row)?, row.get(6)?))
        })
        .optional()?)
}

/// Note that a token was used, at most once a minute so reads stay cheap.
pub fn touch_token(conn: &Connection, id: i64) -> Result<()> {
    let now = now();
    conn.execute(
        "UPDATE api_tokens SET last_used_at = ?2 WHERE id = ?1 AND (last_used_at IS NULL OR last_used_at < ?2 - 60)",
        [id, now],
    )?;
    Ok(())
}

/// Whether any enabled user exists (the loopback auto-admin rule applies only without one).
pub fn any_enabled(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM users WHERE disabled = 0)",
        [],
        |row| row.get(0),
    )?)
}

pub fn revoke_token(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.execute("DELETE FROM api_tokens WHERE id = ?1", [id])? == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        Db,
        galleries::{self, GalleryPatch, NewGallery},
        testing,
    };

    fn moderator(db: &Db, name: &str, policy: Policy) -> User {
        let hash = hash_password("correct horse").unwrap();
        db.write_quiet(|tx| {
            create(
                tx,
                &NewUser {
                    name: name.into(),
                    password_hash: hash,
                    role: Role::Moderator,
                    policy,
                },
            )
        })
        .unwrap()
    }

    #[test]
    fn passwords_use_argon2id_and_verify() {
        let hash = hash_password("correct horse").unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert!(verify_password("correct horse", &hash));
        assert!(!verify_password("wrong horse!", &hash));
        assert!(!verify_password("correct horse", "not a hash"));
        assert_ne!(
            hash,
            hash_password("correct horse").unwrap(),
            "salts differ"
        );
        assert!(hash_password("short").is_err());
        assert!(hash_password(&"x".repeat(MAX_PASSWORD_BYTES + 1)).is_err());
    }

    #[test]
    fn users_are_unique_case_insensitively_and_authenticate() {
        let (_dir, db) = testing::open();
        let user = moderator(&db, "Alice", Policy::default());
        assert_eq!(user.role, Role::Moderator);
        let hash = hash_password("another pass").unwrap();
        let duplicate = db.write_quiet(|tx| {
            create(
                tx,
                &NewUser {
                    name: "alice".into(),
                    password_hash: hash.clone(),
                    role: Role::Admin,
                    policy: Policy::default(),
                },
            )
        });
        assert!(format!("{:#}", duplicate.unwrap_err()).contains("already exists"));
        for bad in ["", "has space", "x'--"] {
            let result = db.write_quiet(|tx| {
                create(
                    tx,
                    &NewUser {
                        name: bad.into(),
                        password_hash: hash.clone(),
                        role: Role::Admin,
                        policy: Policy::default(),
                    },
                )
            });
            assert!(result.is_err(), "{bad:?}");
        }
        let plain = db.write_quiet(|tx| {
            create(
                tx,
                &NewUser {
                    name: "bob".into(),
                    password_hash: "plaintext".into(),
                    role: Role::Admin,
                    policy: Policy::default(),
                },
            )
        });
        assert!(plain.is_err());

        let login = |name, password| db.read(|c| authenticate(c, name, password)).unwrap();
        assert_eq!(login("ALICE", "correct horse").unwrap().id, user.id);
        assert!(login("alice", "wrong password").is_none());
        assert!(login("nobody", "correct horse").is_none());
        db.write_quiet(|tx| {
            update(
                tx,
                user.id,
                &UserPatch {
                    disabled: Some(true),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        assert!(
            login("alice", "correct horse").is_none(),
            "disabled users cannot log in"
        );
        assert_eq!(db.read(list).unwrap().len(), 1);
    }

    #[test]
    fn policies_round_trip_as_documented_json() {
        let policy: Policy = serde_json::from_str(
            r#"{"actions":["create","edit","move"],"galleries":{"only":["a","b"]},
                "added_after":1764547200,"added_before":null,"max_jobs_per_day":50}"#,
        )
        .unwrap();
        assert_eq!(
            policy.galleries,
            GalleryScope::Only(vec!["a".into(), "b".into()])
        );
        assert_eq!(policy.max_jobs_per_day, Some(50));
        assert!(policy.allows(Action::Move) && !policy.allows(Action::Delete));
        let again: Policy = serde_json::from_str(&serde_json::to_string(&policy).unwrap()).unwrap();
        assert_eq!(again, policy);
        assert_eq!(
            serde_json::to_string(&GalleryScope::Own).unwrap(),
            "\"own\""
        );
        assert_eq!(
            serde_json::to_string(&GalleryScope::All).unwrap(),
            "\"all\""
        );
        assert_eq!(
            serde_json::from_str::<Policy>("{}").unwrap(),
            Policy::default()
        );
        assert!(serde_json::from_str::<Policy>(r#"{"actions":["fly"]}"#).is_err());
        assert!(serde_json::from_str::<Policy>(r#"{"bogus":1}"#).is_err());
    }

    #[test]
    fn permissions_cover_actions_galleries_and_dates() {
        let (_dir, db) = testing::open();
        let admin = db
            .write_quiet(|tx| {
                create(
                    tx,
                    &NewUser {
                        name: "root".into(),
                        password_hash: hash_password("correct horse")?,
                        role: Role::Admin,
                        policy: Policy::default(),
                    },
                )
            })
            .unwrap();
        let policy = Policy {
            actions: [Action::Edit, Action::Move].into(),
            galleries: GalleryScope::Own,
            added_after: Some(1_000),
            added_before: Some(2_000),
            max_jobs_per_day: None,
        };
        let moderator = moderator(&db, "mod", policy);
        let own = db
            .write(|tx| {
                galleries::create(
                    tx,
                    &NewGallery {
                        owner_id: Some(moderator.id),
                        ..NewGallery::new("Own")
                    },
                )
            })
            .unwrap();
        let foreign = db
            .write(|tx| galleries::create(tx, &NewGallery::new("Foreign")))
            .unwrap();

        assert!(admin.can(Action::Delete) && admin.can_access(&foreign));
        assert!(moderator.can(Action::Edit) && !moderator.can(Action::Delete));
        assert!(moderator.can_access(&own) && !moderator.can_access(&foreign));
        assert!(moderator.can_change_item(Action::Edit, &own, 1_000));
        assert!(
            !moderator.can_change_item(Action::Edit, &own, 999),
            "before the window"
        );
        assert!(
            !moderator.can_change_item(Action::Edit, &own, 2_000),
            "after the window"
        );
        assert!(!moderator.can_change_item(Action::Edit, &foreign, 1_500));
        assert!(!moderator.can_change_item(Action::Delete, &own, 1_500));
        assert!(admin.can_change_item(Action::Delete, &foreign, 5));

        let scoped = User {
            policy: Policy {
                galleries: GalleryScope::Only(vec![foreign.slug.clone()]),
                ..moderator.policy.clone()
            },
            ..moderator.clone()
        };
        assert!(scoped.can_access(&foreign) && !scoped.can_access(&own));
        let all = User {
            policy: Policy {
                galleries: GalleryScope::All,
                ..Policy::default()
            },
            ..moderator.clone()
        };
        assert!(all.can_access(&own) && all.can_access(&foreign));
        let disabled = User {
            disabled: true,
            ..admin.clone()
        };
        assert!(!disabled.can(Action::Edit) && !disabled.can_access(&own));
        let _ = GalleryPatch::default();
    }

    #[test]
    fn sessions_store_only_hashes_and_expire() {
        let (_dir, db) = testing::open();
        let user = moderator(&db, "alice", Policy::default());
        let created = db
            .write_quiet(|tx| create_session(tx, user.id, 3600, Some("203.0.113.9"), Some("agent")))
            .unwrap();
        let stored: Vec<u8> = db
            .read(|c| Ok(c.query_row("SELECT token_hash FROM sessions", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(stored, sha256(&created.token));
        assert_ne!(stored, created.token.as_bytes());
        let found = db.read(|c| session(c, &created.token)).unwrap().unwrap();
        assert_eq!(
            (found.user.id, found.csrf.as_str()),
            (user.id, created.csrf.as_str())
        );
        assert!(db.read(|c| session(c, "bogus")).unwrap().is_none());

        let stale = db
            .write_quiet(|tx| create_session(tx, user.id, -10, None, None))
            .unwrap();
        assert!(db.read(|c| session(c, &stale.token)).unwrap().is_none());
        assert_eq!(db.write_quiet(|tx| purge_expired_sessions(tx)).unwrap(), 1);

        db.write_quiet(|tx| {
            update(
                tx,
                user.id,
                &UserPatch {
                    password_hash: Some(hash_password("a new password")?),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        assert!(
            db.read(|c| session(c, &created.token)).unwrap().is_none(),
            "a password change ends sessions"
        );
        let again = db
            .write_quiet(|tx| create_session(tx, user.id, 3600, None, None))
            .unwrap();
        assert!(
            db.write_quiet(|tx| delete_session(tx, &again.token))
                .unwrap()
        );
        assert!(
            !db.write_quiet(|tx| delete_session(tx, &again.token))
                .unwrap()
        );
    }

    #[test]
    fn api_tokens_are_hashed_listed_expiring_and_revocable() {
        let (_dir, db) = testing::open();
        let user = moderator(&db, "alice", Policy::default());
        let (info, secret) = db
            .write_quiet(|tx| create_token(tx, user.id, "agent", None))
            .unwrap();
        assert!(secret.starts_with("yxt_") && secret.len() == 68);
        assert_eq!(
            (info.name.as_str(), info.user_name.as_str()),
            ("agent", "alice")
        );
        let stored: Vec<u8> = db
            .read(|c| Ok(c.query_row("SELECT token_hash FROM api_tokens", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(stored, sha256(&secret));

        let (found, id) = db
            .read(|c| authenticate_token(c, &secret))
            .unwrap()
            .unwrap();
        assert_eq!((found.id, id), (user.id, info.id));
        assert!(
            db.read(|c| authenticate_token(c, "yxt_nope"))
                .unwrap()
                .is_none()
        );
        assert!(
            db.read(|c| authenticate_token(c, &secret[4..]))
                .unwrap()
                .is_none()
        );
        db.write_quiet(|tx| touch_token(tx, id)).unwrap();
        let listed = db.read(|c| list_tokens(c, None)).unwrap();
        assert!(listed[0].last_used_at.is_some());
        assert!(db.read(|c| list_tokens(c, Some(999))).unwrap().is_empty());

        let (_, expired) = db
            .write_quiet(|tx| create_token(tx, user.id, "old", Some(now() - 1)))
            .unwrap();
        assert!(
            db.read(|c| authenticate_token(c, &expired))
                .unwrap()
                .is_none()
        );
        assert!(
            db.write_quiet(|tx| create_token(tx, user.id, "  ", None))
                .is_err()
        );

        db.write_quiet(|tx| {
            update(
                tx,
                user.id,
                &UserPatch {
                    disabled: Some(true),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        assert!(
            db.read(|c| authenticate_token(c, &secret))
                .unwrap()
                .is_none()
        );
        assert!(db.write_quiet(|tx| revoke_token(tx, id)).unwrap());
        assert!(!db.write_quiet(|tx| revoke_token(tx, id)).unwrap());
        // Removing a user removes their tokens and sessions.
        assert!(db.write_quiet(|tx| remove(tx, user.id)).unwrap());
        assert!(db.read(|c| list_tokens(c, None)).unwrap().is_empty());
    }
}
