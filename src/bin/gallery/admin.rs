//! Managing galleries, staff accounts and API tokens.

use std::{
    collections::BTreeSet,
    fmt::Write as _,
    io::{self, BufRead, IsTerminal},
    process::ExitCode,
};

use anyhow::{Context, Result, bail, ensure};
use gallery::{
    Config, Db,
    db::{
        Page,
        galleries::{self, Gallery, GalleryPatch, ListParams, Sort},
        items::{self, ItemStatus},
        tags,
        users::{self, Action, GalleryScope, NewUser, Policy, Role, User, UserPatch},
    },
    media::MediaStore,
    util::now,
};

use crate::args::{Common, GalleryCommand, PolicyArgs, TokenCommand, UserCommand};

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn wants_json(common: &Common) -> bool {
    common.json || !io::stdout().is_terminal()
}

fn gallery_by_slug(db: &Db, slug: &str) -> Result<Gallery> {
    db.read(|conn| galleries::get_by_slug(conn, slug))?
        .with_context(|| format!("there is no gallery {slug:?}"))
}

pub(crate) fn gallery(
    common: &Common,
    config: &Config,
    command: GalleryCommand,
) -> Result<ExitCode> {
    let db = Db::open(&config.data_dir)?;
    match command {
        GalleryCommand::List {
            sort,
            tag,
            page,
            per_page,
        } => {
            let params = ListParams {
                include_hidden: true,
                tag,
                ..ListParams::new(sort.parse::<Sort>()?, Page::numbered(page, per_page))
            };
            let listing = db.read(|conn| galleries::list(conn, &params))?;
            if wants_json(common) {
                print_json(&listing)?;
            } else {
                for gallery in &listing.items {
                    println!(
                        "{:<40} {:<7} {:>6} images {:>8} views  {}",
                        gallery.slug,
                        gallery.status,
                        gallery.item_count,
                        gallery.view_count,
                        gallery.title
                    );
                }
                if listing.has_more {
                    eprintln!("gallery: more galleries follow; use --page {}", page + 1);
                }
            }
        }
        GalleryCommand::Show { slug } => {
            let gallery = gallery_by_slug(&db, &slug)?;
            let (tag_list, review) = db.read(|conn| {
                Ok((
                    tags::gallery_tags(conn, gallery.id)?,
                    items::count(conn, gallery.id, ItemStatus::Review)?,
                ))
            })?;
            if wants_json(common) {
                print_json(&serde_json::json!({
                    "gallery": gallery,
                    "tags": tag_list,
                    "review_items": review,
                }))?;
            } else {
                println!("{}", gallery.title);
                println!("  slug         {}", gallery.slug);
                println!("  status       {}", gallery.status);
                println!(
                    "  images       {} public, {review} in review",
                    gallery.item_count
                );
                println!("  views        {}", gallery.view_count);
                if !gallery.query.is_empty() {
                    println!("  search       {}", gallery.query);
                }
                if let Some(url) = &gallery.source_url {
                    println!("  source       {url}");
                }
                if !tag_list.is_empty() {
                    let names: Vec<_> = tag_list.iter().map(|tag| tag.name.as_str()).collect();
                    println!("  tags         {}", names.join(", "));
                }
                if !gallery.description.is_empty() {
                    println!("  description  {}", gallery.description);
                }
            }
        }
        GalleryCommand::Edit {
            slug,
            title,
            description,
            status,
            tags,
            cover,
        } => {
            let current = gallery_by_slug(&db, &slug)?;
            let updated = db.write(|tx| {
                let cover_item_id = cover
                    .as_deref()
                    .map(|key| {
                        items::get_by_key(tx, current.id, key)?
                            .map(|view| Some(view.item.id))
                            .with_context(|| format!("there is no image {key:?} in {slug}"))
                    })
                    .transpose()?;
                let patch = GalleryPatch {
                    title,
                    description,
                    status,
                    tags,
                    cover_item_id,
                    ..GalleryPatch::default()
                };
                galleries::update(tx, current.id, &patch)
            })?;
            let updated = updated.context("the gallery was deleted meanwhile")?;
            if wants_json(common) {
                print_json(&updated)?;
            } else {
                eprintln!("gallery: updated {}", updated.slug);
            }
        }
        GalleryCommand::Delete { slug, yes } => {
            ensure!(
                yes,
                "deleting {slug} removes all its images; repeat with --yes to confirm"
            );
            let current = gallery_by_slug(&db, &slug)?;
            let media = MediaStore::new(&config.data_dir);
            ensure!(
                galleries::delete_with_media(&db, &media, current.id)?,
                "the gallery was deleted meanwhile"
            );
            eprintln!("gallery: deleted {slug}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Read a password from one line of `input`, without the line break.
fn read_password(input: &mut impl BufRead) -> Result<String> {
    let mut line = String::new();
    input.read_line(&mut line).context("read the password")?;
    let password = line.trim_end_matches(['\r', '\n']);
    ensure!(!password.is_empty(), "no password on standard input");
    Ok(password.to_owned())
}

/// Midnight UTC of a `YYYY-MM-DD` date, in unix seconds; or a plain number of seconds.
fn parse_date(text: &str) -> Result<i64> {
    let text = text.trim();
    if let Ok(seconds) = text.parse::<i64>() {
        return Ok(seconds);
    }
    let invalid = || format!("{text:?} is not a date like 2026-12-01");
    let mut parts = text.splitn(3, '-');
    let mut next = || -> Result<i64> {
        parts
            .next()
            .and_then(|part| part.parse().ok())
            .with_context(invalid)
    };
    let (year, month, day) = (next()?, next()?, next()?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + i64::from(leap),
        _ => bail!(invalid()),
    };
    ensure!(
        (1..=month_days).contains(&day) && (1..=9999).contains(&year),
        "{}",
        invalid()
    );
    // Days since 1970-01-01 (Howard Hinnant's civil-date algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let year_of_era = y - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Ok((era * 146_097 + day_of_era - 719_468) * 86_400)
}

/// `none` clears a bound; anything else is a date.
fn parse_bound(text: &str) -> Result<Option<i64>> {
    if text.trim().eq_ignore_ascii_case("none") {
        Ok(None)
    } else {
        parse_date(text).map(Some)
    }
}

fn parse_scope(text: &str) -> Result<GalleryScope> {
    Ok(match text.trim() {
        "own" => GalleryScope::Own,
        "all" => GalleryScope::All,
        list => {
            let slugs: Vec<String> = list
                .split(',')
                .map(str::trim)
                .filter(|slug| !slug.is_empty())
                .map(str::to_owned)
                .collect();
            ensure!(
                !slugs.is_empty(),
                "--galleries needs own, all, or gallery slugs"
            );
            GalleryScope::Only(slugs)
        }
    })
}

/// Apply the options that were given on top of `policy`.
fn apply_policy(policy: &mut Policy, args: &PolicyArgs) -> Result<()> {
    if let Some(actions) = &args.actions {
        policy.actions = actions
            .iter()
            .map(|action| action.trim())
            .filter(|action| !action.is_empty())
            .map(|action| action.parse::<Action>())
            .collect::<Result<BTreeSet<_>>>()?;
    }
    if let Some(scope) = &args.galleries {
        policy.galleries = parse_scope(scope)?;
    }
    if let Some(after) = &args.added_after {
        policy.added_after = parse_bound(after)?;
    }
    if let Some(before) = &args.added_before {
        policy.added_before = parse_bound(before)?;
    }
    if let Some(max) = args.max_jobs_per_day {
        policy.max_jobs_per_day = (max > 0).then_some(max);
    }
    Ok(())
}

fn user_by_name(db: &Db, name: &str) -> Result<User> {
    db.read(|conn| users::get_by_name(conn, name))?
        .with_context(|| format!("there is no user {name:?}"))
}

fn describe_user(user: &User) -> String {
    let mut line = format!("{:<24} {:<9}", user.name, user.role);
    if user.disabled {
        line.push_str(" disabled");
    }
    if user.role == Role::Moderator {
        let actions: Vec<_> = user.policy.actions.iter().map(|a| a.as_str()).collect();
        let _ = write!(line, " actions: {}", actions.join(","));
        let scope = match &user.policy.galleries {
            GalleryScope::Own => "own".to_owned(),
            GalleryScope::All => "all".to_owned(),
            GalleryScope::Only(slugs) => slugs.join(","),
        };
        let _ = write!(line, "; galleries: {scope}");
        if let Some(after) = user.policy.added_after {
            let _ = write!(line, "; added after {after}");
        }
        if let Some(before) = user.policy.added_before {
            let _ = write!(line, "; added before {before}");
        }
        if let Some(max) = user.policy.max_jobs_per_day {
            let _ = write!(line, "; {max} jobs/day");
        }
    }
    line
}

pub(crate) fn user(common: &Common, config: &Config, command: UserCommand) -> Result<ExitCode> {
    let db = Db::open(&config.data_dir)?;
    match command {
        UserCommand::Add {
            name,
            role,
            password_stdin,
            policy,
        } => {
            ensure!(
                password_stdin,
                "give the password on standard input with --password-stdin"
            );
            let hash = users::hash_password(&read_password(&mut io::stdin().lock())?)?;
            let mut permissions = Policy::default();
            apply_policy(&mut permissions, &policy)?;
            let created = db.write_quiet(|tx| {
                users::create(
                    tx,
                    &NewUser {
                        name,
                        password_hash: hash,
                        role,
                        policy: permissions,
                    },
                )
            })?;
            if wants_json(common) {
                print_json(&created)?;
            } else {
                eprintln!("gallery: added {}", describe_user(&created));
            }
        }
        UserCommand::List => {
            let all = db.read(users::list)?;
            if wants_json(common) {
                print_json(&all)?;
            } else {
                for user in &all {
                    println!("{}", describe_user(user));
                }
            }
        }
        UserCommand::Edit {
            name,
            role,
            password_stdin,
            policy,
            disable,
            enable,
        } => {
            let current = user_by_name(&db, &name)?;
            let password_hash = password_stdin
                .then(|| users::hash_password(&read_password(&mut io::stdin().lock())?))
                .transpose()?;
            let mut permissions = current.policy.clone();
            apply_policy(&mut permissions, &policy)?;
            let patch = UserPatch {
                password_hash,
                role,
                policy: Some(permissions),
                disabled: (disable || enable).then_some(disable),
            };
            let updated = db
                .write_quiet(|tx| users::update(tx, current.id, &patch))?
                .context("the user was removed meanwhile")?;
            if wants_json(common) {
                print_json(&updated)?;
            } else {
                eprintln!("gallery: updated {}", describe_user(&updated));
            }
        }
        UserCommand::Remove { name, yes } => {
            ensure!(
                yes,
                "removing {name} also deletes their tokens; repeat with --yes to confirm"
            );
            let current = user_by_name(&db, &name)?;
            ensure!(
                db.write_quiet(|tx| users::remove(tx, current.id))?,
                "the user was removed meanwhile"
            );
            eprintln!("gallery: removed {name}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn token(common: &Common, config: &Config, command: TokenCommand) -> Result<ExitCode> {
    let db = Db::open(&config.data_dir)?;
    match command {
        TokenCommand::Create {
            user,
            name,
            expires_in_days,
        } => {
            let owner = user_by_name(&db, &user)?;
            let expires_at = expires_in_days.map(|days| now() + i64::from(days) * 86_400);
            let (info, secret) =
                db.write_quiet(|tx| users::create_token(tx, owner.id, &name, expires_at))?;
            if wants_json(common) {
                print_json(&serde_json::json!({ "token": secret, "info": info }))?;
            } else {
                eprintln!(
                    "gallery: token {} created for {}. It is shown only once:",
                    info.id, owner.name
                );
                println!("{secret}");
            }
        }
        TokenCommand::List { user } => {
            let user_id = user
                .map(|name| user_by_name(&db, &name))
                .transpose()?
                .map(|u| u.id);
            let tokens = db.read(|conn| users::list_tokens(conn, user_id))?;
            if wants_json(common) {
                print_json(&tokens)?;
            } else {
                for token in &tokens {
                    let used = token
                        .last_used_at
                        .map_or_else(|| "never used".to_owned(), |at| format!("used {at}"));
                    let expires = token
                        .expires_at
                        .map_or_else(String::new, |at| format!(", expires {at}"));
                    println!(
                        "{:>4}  {:<24} {:<24} {used}{expires}",
                        token.id, token.user_name, token.name
                    );
                }
            }
        }
        TokenCommand::Revoke { id } => {
            ensure!(
                db.write_quiet(|tx| users::revoke_token(tx, id))?,
                "there is no token {id}"
            );
            eprintln!("gallery: revoked token {id}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_midnight_utc() {
        assert_eq!(parse_date("1970-01-01").unwrap(), 0);
        assert_eq!(parse_date("2026-12-01").unwrap(), 1_796_083_200);
        assert_eq!(parse_date("2024-02-29").unwrap(), 1_709_164_800);
        assert_eq!(parse_date("1969-12-31").unwrap(), -86_400);
        assert_eq!(parse_date("1764547200").unwrap(), 1_764_547_200);
        for bad in [
            "",
            "2026-13-01",
            "2026-02-29",
            "2026-04-31",
            "2026-12",
            "yesterday",
            "2026-1-x",
        ] {
            assert!(parse_date(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_bound("none").unwrap(), None);
        assert_eq!(parse_bound("2026-12-01").unwrap(), Some(1_796_083_200));
    }

    #[test]
    fn scopes_and_actions_parse() {
        assert_eq!(parse_scope("own").unwrap(), GalleryScope::Own);
        assert_eq!(parse_scope("all").unwrap(), GalleryScope::All);
        assert_eq!(
            parse_scope("foxes, cats").unwrap(),
            GalleryScope::Only(vec!["foxes".into(), "cats".into()])
        );
        assert!(parse_scope(" , ").is_err());

        let mut policy = Policy::default();
        let args = PolicyArgs {
            actions: Some(vec!["edit".into(), "move".into()]),
            galleries: Some("all".into()),
            added_after: Some("2026-12-01".into()),
            max_jobs_per_day: Some(5),
            ..PolicyArgs::default()
        };
        apply_policy(&mut policy, &args).unwrap();
        assert_eq!(policy.actions, [Action::Edit, Action::Move].into());
        assert_eq!(policy.galleries, GalleryScope::All);
        assert_eq!(
            (policy.added_after, policy.max_jobs_per_day),
            (Some(1_796_083_200), Some(5))
        );
        // Options that are absent leave the policy alone; `none` and 0 clear.
        apply_policy(
            &mut policy,
            &PolicyArgs {
                added_after: Some("none".into()),
                max_jobs_per_day: Some(0),
                ..PolicyArgs::default()
            },
        )
        .unwrap();
        assert_eq!((policy.added_after, policy.max_jobs_per_day), (None, None));
        assert_eq!(policy.actions.len(), 2);
        let bad = PolicyArgs {
            actions: Some(vec!["fly".into()]),
            ..PolicyArgs::default()
        };
        assert!(apply_policy(&mut policy, &bad).is_err());
    }

    #[test]
    fn passwords_are_one_line_of_input() {
        assert_eq!(
            read_password(&mut &b"correct horse\r\nignored\n"[..]).unwrap(),
            "correct horse"
        );
        assert_eq!(read_password(&mut &b" spaced \n"[..]).unwrap(), " spaced ");
        assert!(read_password(&mut &b"\n"[..]).is_err());
        assert!(read_password(&mut &b""[..]).is_err());
    }

    #[test]
    fn users_are_described_with_their_permissions() {
        let (_dir, config) = {
            let dir = tempfile::tempdir().unwrap();
            let config = Config {
                data_dir: dir.path().to_owned(),
                ..Config::default()
            };
            (dir, config)
        };
        let db = Db::open(&config.data_dir).unwrap();
        let user = db
            .write_quiet(|tx| {
                users::create(
                    tx,
                    &NewUser {
                        name: "mod".into(),
                        password_hash: users::hash_password("correct horse")?,
                        role: Role::Moderator,
                        policy: Policy {
                            actions: [Action::Edit].into(),
                            galleries: GalleryScope::Only(vec!["a".into()]),
                            max_jobs_per_day: Some(3),
                            ..Policy::default()
                        },
                    },
                )
            })
            .unwrap();
        let line = describe_user(&user);
        assert!(line.contains("moderator") && line.contains("actions: edit"));
        assert!(line.contains("galleries: a") && line.contains("3 jobs/day"));
    }
}
