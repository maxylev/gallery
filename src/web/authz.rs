//! Who may do what: one function, [`authorize`], used by every write path.
//!
//! A [`Principal`] is the authenticated staff member behind a request (a session,
//! an API token, or the synthetic local admin of a loopback-only setup). An
//! [`Action`] is something to do; a [`Target`] is what it is done to. Admins may
//! do everything; a moderator needs the action in their policy, the target
//! gallery in their scope and, for changes to single items, the item's `added_at`
//! inside the policy's date bounds. The per-day job quota depends on stored
//! data, so [`check_quota`] takes the number of jobs already created today.

use std::fmt;

use crate::db::{
    galleries::Gallery,
    users::{self, Role, User},
};

/// How a request proved who it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// A login session cookie: writes need the CSRF token.
    Session,
    /// A bearer API token: no CSRF.
    Token,
    /// The synthetic admin of a loopback-only, user-less installation.
    Local,
}

/// The authenticated staff member of a request.
#[derive(Debug, Clone)]
pub struct Principal {
    pub user: User,
    pub via: Via,
    /// The CSRF token of the session (also derived for the local admin).
    pub csrf: Option<String>,
}

impl Principal {
    /// The user to record as owner or author, `None` for the local admin.
    pub fn user_id(&self) -> Option<i64> {
        (self.via != Via::Local).then_some(self.user.id)
    }

    pub fn is_admin(&self) -> bool {
        self.user.role == Role::Admin && !self.user.disabled
    }

    /// The synthetic admin used when no user exists and the server is local.
    pub fn local_admin(csrf: String) -> Self {
        Self {
            user: User {
                id: 0,
                name: "local".into(),
                role: Role::Admin,
                policy: users::Policy::default(),
                disabled: false,
                created_at: 0,
            },
            via: Via::Local,
            csrf: Some(csrf),
        }
    }
}

/// Something staff can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    Create,
    Collect,
    Upload,
    Edit,
    Move,
    Delete,
    Export,
    Jobs,
    /// Admin only: manage users.
    Users,
    /// Admin only: manage API tokens.
    Tokens,
    /// Admin only: see the proxy pool, LLM and system status.
    Settings,
}

impl Action {
    /// The policy action that grants this one, `None` for the admin-only actions.
    fn policy_action(self) -> Option<users::Action> {
        Some(match self {
            Self::Create => users::Action::Create,
            Self::Collect => users::Action::Collect,
            Self::Upload => users::Action::Upload,
            Self::Edit => users::Action::Edit,
            Self::Move => users::Action::Move,
            Self::Delete => users::Action::Delete,
            Self::Export => users::Action::Export,
            Self::Jobs => users::Action::Jobs,
            Self::Users | Self::Tokens | Self::Settings => return None,
        })
    }

    /// Whether the date bounds of a policy limit this action on single items.
    fn is_item_change(self) -> bool {
        matches!(self, Self::Edit | Self::Move | Self::Delete)
    }
}

/// What an action is done to.
#[derive(Debug, Clone, Copy)]
pub enum Target<'a> {
    /// Nothing in particular (a new gallery, a listing, the admin pages).
    Nothing,
    Gallery(&'a Gallery),
    /// One item of a gallery, added at `added_at`.
    Item {
        gallery: &'a Gallery,
        added_at: i64,
    },
    /// A background job: who started it and the gallery it works on.
    Job {
        user_id: Option<i64>,
        gallery: Option<&'a Gallery>,
    },
}

/// Why a request is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denied {
    Disabled,
    /// Only admins may do this.
    AdminOnly,
    /// The policy does not list the action.
    ActionNotAllowed,
    /// The gallery is outside the policy's scope.
    OutOfScope,
    /// The item was added outside the policy's date bounds.
    DateBounds,
    /// The daily job quota is used up.
    QuotaExceeded,
}

impl Denied {
    /// The machine-readable code of API errors.
    pub fn code(self) -> &'static str {
        match self {
            Self::Disabled => "account_disabled",
            Self::AdminOnly => "admin_only",
            Self::ActionNotAllowed => "action_not_allowed",
            Self::OutOfScope => "out_of_scope",
            Self::DateBounds => "date_bounds",
            Self::QuotaExceeded => "quota_exceeded",
        }
    }
}

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disabled => "this account is disabled",
            Self::AdminOnly => "only administrators may do this",
            Self::ActionNotAllowed => "your account may not do this",
            Self::OutOfScope => "this gallery is outside your scope",
            Self::DateBounds => "this image was added outside the dates you may change",
            Self::QuotaExceeded => "the daily limit of jobs is used up",
        })
    }
}

/// Decide whether `principal` may perform `action` on `target`.
pub fn authorize(principal: &Principal, action: Action, target: &Target<'_>) -> Result<(), Denied> {
    let user = &principal.user;
    if user.disabled {
        return Err(Denied::Disabled);
    }
    if user.role == Role::Admin {
        return Ok(());
    }
    let Some(needed) = action.policy_action() else {
        return Err(Denied::AdminOnly);
    };
    if !user.policy.allows(needed) {
        return Err(Denied::ActionNotAllowed);
    }
    match target {
        Target::Nothing => Ok(()),
        Target::Gallery(gallery) => scope(user, gallery),
        Target::Item { gallery, added_at } => {
            scope(user, gallery)?;
            if action.is_item_change() && !user.policy.covers_added_at(*added_at) {
                return Err(Denied::DateBounds);
            }
            Ok(())
        }
        Target::Job {
            user_id, gallery, ..
        } => {
            if *user_id == Some(user.id) {
                return Ok(());
            }
            match gallery {
                Some(gallery) => scope(user, gallery),
                None => Err(Denied::OutOfScope),
            }
        }
    }
}

fn scope(user: &User, gallery: &Gallery) -> Result<(), Denied> {
    if user.policy.covers(user.id, gallery) {
        Ok(())
    } else {
        Err(Denied::OutOfScope)
    }
}

/// Enforce `max_jobs_per_day`, given how many jobs the user created today.
pub fn check_quota(principal: &Principal, created_today: i64) -> Result<(), Denied> {
    let user = &principal.user;
    if user.role == Role::Admin {
        return Ok(());
    }
    match user.policy.max_jobs_per_day {
        Some(max) if created_today >= i64::from(max) => Err(Denied::QuotaExceeded),
        _ => Ok(()),
    }
}

/// Whether `principal` may use `action` at all, ignoring targets (for showing buttons).
pub fn may(principal: &Principal, action: Action) -> bool {
    authorize(principal, action, &Target::Nothing).is_ok()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::db::{
        galleries::GalleryStatus,
        users::{GalleryScope, Policy},
    };

    fn gallery(id: i64, slug: &str, owner: Option<i64>) -> Gallery {
        Gallery {
            id,
            slug: slug.into(),
            title: slug.into(),
            description: String::new(),
            query: String::new(),
            source_url: None,
            domain: None,
            lang: None,
            status: GalleryStatus::Public,
            owner_id: owner,
            cover_item_id: None,
            item_count: 0,
            view_count: 0,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn principal(role: Role, policy: Policy, disabled: bool) -> Principal {
        Principal {
            user: User {
                id: 7,
                name: "u".into(),
                role,
                policy,
                disabled,
                created_at: 0,
            },
            via: Via::Session,
            csrf: Some("c".into()),
        }
    }

    fn policy(actions: &[users::Action], galleries: GalleryScope) -> Policy {
        Policy {
            actions: actions.iter().copied().collect::<BTreeSet<_>>(),
            galleries,
            ..Policy::default()
        }
    }

    const ALL: [Action; 11] = [
        Action::Create,
        Action::Collect,
        Action::Upload,
        Action::Edit,
        Action::Move,
        Action::Delete,
        Action::Export,
        Action::Jobs,
        Action::Users,
        Action::Tokens,
        Action::Settings,
    ];

    #[test]
    fn admins_may_do_everything_unless_disabled() {
        let own = gallery(1, "a", Some(99));
        let admin = principal(Role::Admin, Policy::default(), false);
        for action in ALL {
            assert_eq!(authorize(&admin, action, &Target::Gallery(&own)), Ok(()));
            assert_eq!(authorize(&admin, action, &Target::Nothing), Ok(()));
        }
        let off = principal(Role::Admin, Policy::default(), true);
        for action in ALL {
            assert_eq!(
                authorize(&off, action, &Target::Nothing),
                Err(Denied::Disabled)
            );
        }
        assert!(Principal::local_admin("x".into()).is_admin());
        assert_eq!(Principal::local_admin("x".into()).user_id(), None);
    }

    #[test]
    fn moderators_never_get_admin_actions() {
        let all = policy(
            &[
                users::Action::Create,
                users::Action::Collect,
                users::Action::Upload,
                users::Action::Edit,
                users::Action::Move,
                users::Action::Delete,
                users::Action::Export,
                users::Action::Jobs,
            ],
            GalleryScope::All,
        );
        let moderator = principal(Role::Moderator, all, false);
        for action in [Action::Users, Action::Tokens, Action::Settings] {
            assert_eq!(
                authorize(&moderator, action, &Target::Nothing),
                Err(Denied::AdminOnly)
            );
        }
        assert!(may(&moderator, Action::Create));
    }

    #[test]
    fn actions_must_be_listed() {
        let m = principal(
            Role::Moderator,
            policy(&[users::Action::Edit], GalleryScope::All),
            false,
        );
        let g = gallery(1, "a", None);
        // (action, expected) for a gallery in scope.
        let table = [
            (Action::Edit, Ok(())),
            (Action::Collect, Err(Denied::ActionNotAllowed)),
            (Action::Delete, Err(Denied::ActionNotAllowed)),
            (Action::Move, Err(Denied::ActionNotAllowed)),
            (Action::Export, Err(Denied::ActionNotAllowed)),
            (Action::Upload, Err(Denied::ActionNotAllowed)),
            (Action::Create, Err(Denied::ActionNotAllowed)),
            (Action::Jobs, Err(Denied::ActionNotAllowed)),
        ];
        for (action, expected) in table {
            assert_eq!(
                authorize(&m, action, &Target::Gallery(&g)),
                expected,
                "{action:?}"
            );
        }
    }

    #[test]
    fn gallery_scopes_own_all_and_only() {
        let mine = gallery(1, "mine", Some(7));
        let theirs = gallery(2, "theirs", Some(8));
        let nobody = gallery(3, "nobody", None);
        let listed = gallery(4, "listed", Some(8));
        let actions = [users::Action::Edit];
        let own = principal(Role::Moderator, policy(&actions, GalleryScope::Own), false);
        let all = principal(Role::Moderator, policy(&actions, GalleryScope::All), false);
        let only = principal(
            Role::Moderator,
            policy(&actions, GalleryScope::Only(vec!["listed".into()])),
            false,
        );
        let table: [(&Principal, &Gallery, bool); 12] = [
            (&own, &mine, true),
            (&own, &theirs, false),
            (&own, &nobody, false),
            (&own, &listed, false),
            (&all, &mine, true),
            (&all, &theirs, true),
            (&all, &nobody, true),
            (&all, &listed, true),
            (&only, &mine, false),
            (&only, &theirs, false),
            (&only, &nobody, false),
            (&only, &listed, true),
        ];
        for (who, target, allowed) in table {
            let got = authorize(who, Action::Edit, &Target::Gallery(target));
            assert_eq!(
                got.is_ok(),
                allowed,
                "{:?} on {}",
                who.user.policy.galleries,
                target.slug
            );
            if !allowed {
                assert_eq!(got, Err(Denied::OutOfScope));
            }
        }
    }

    #[test]
    fn date_bounds_limit_item_changes_only() {
        let g = gallery(1, "a", Some(7));
        let mut p = policy(
            &[
                users::Action::Edit,
                users::Action::Move,
                users::Action::Delete,
                users::Action::Collect,
                users::Action::Export,
            ],
            GalleryScope::All,
        );
        p.added_after = Some(1_000);
        p.added_before = Some(2_000);
        let m = principal(Role::Moderator, p, false);
        // (added_at, allowed): the lower bound is inclusive, the upper exclusive.
        for (added_at, allowed) in [
            (999, false),
            (1_000, true),
            (1_999, true),
            (2_000, false),
            (5_000, false),
        ] {
            for action in [Action::Edit, Action::Move, Action::Delete] {
                let got = authorize(
                    &m,
                    action,
                    &Target::Item {
                        gallery: &g,
                        added_at,
                    },
                );
                assert_eq!(got.is_ok(), allowed, "{action:?} at {added_at}");
                if !allowed {
                    assert_eq!(got, Err(Denied::DateBounds));
                }
            }
            // Collecting and exporting are not item-level changes.
            for action in [Action::Collect, Action::Export] {
                assert_eq!(
                    authorize(
                        &m,
                        action,
                        &Target::Item {
                            gallery: &g,
                            added_at
                        }
                    ),
                    Ok(())
                );
            }
        }
        // Bounds never help outside the gallery scope.
        let other = gallery(2, "b", Some(8));
        let own_only = principal(
            Role::Moderator,
            Policy {
                galleries: GalleryScope::Own,
                ..m.user.policy.clone()
            },
            false,
        );
        assert_eq!(
            authorize(
                &own_only,
                Action::Edit,
                &Target::Item {
                    gallery: &other,
                    added_at: 1_500
                }
            ),
            Err(Denied::OutOfScope)
        );
    }

    #[test]
    fn open_ended_bounds() {
        let g = gallery(1, "a", None);
        let mut p = policy(&[users::Action::Delete], GalleryScope::All);
        p.added_after = Some(100);
        let m = principal(Role::Moderator, p, false);
        let at = |added_at| {
            authorize(
                &m,
                Action::Delete,
                &Target::Item {
                    gallery: &g,
                    added_at,
                },
            )
        };
        assert_eq!(at(99), Err(Denied::DateBounds));
        assert_eq!(at(100), Ok(()));
        assert_eq!(at(i64::MAX), Ok(()));
    }

    #[test]
    fn jobs_belong_to_their_creator_or_the_gallery_scope() {
        let mine = gallery(1, "mine", Some(7));
        let theirs = gallery(2, "theirs", Some(8));
        let m = principal(
            Role::Moderator,
            policy(&[users::Action::Jobs], GalleryScope::Own),
            false,
        );
        let job = |user_id, gallery| Target::Job { user_id, gallery };
        assert_eq!(
            authorize(&m, Action::Jobs, &job(Some(7), Some(&theirs))),
            Ok(())
        );
        assert_eq!(authorize(&m, Action::Jobs, &job(Some(7), None)), Ok(()));
        assert_eq!(
            authorize(&m, Action::Jobs, &job(Some(8), Some(&mine))),
            Ok(())
        );
        assert_eq!(
            authorize(&m, Action::Jobs, &job(Some(8), Some(&theirs))),
            Err(Denied::OutOfScope)
        );
        assert_eq!(
            authorize(&m, Action::Jobs, &job(None, None)),
            Err(Denied::OutOfScope)
        );
        let without = principal(
            Role::Moderator,
            policy(&[users::Action::Edit], GalleryScope::All),
            false,
        );
        assert_eq!(
            authorize(&without, Action::Jobs, &job(Some(7), None)),
            Err(Denied::ActionNotAllowed)
        );
    }

    #[test]
    fn the_daily_quota() {
        let mut p = policy(&[users::Action::Collect], GalleryScope::All);
        let unlimited = principal(Role::Moderator, p.clone(), false);
        assert_eq!(check_quota(&unlimited, 10_000), Ok(()));
        p.max_jobs_per_day = Some(3);
        let limited = principal(Role::Moderator, p.clone(), false);
        for (today, ok) in [(0, true), (2, true), (3, false), (4, false)] {
            assert_eq!(check_quota(&limited, today).is_ok(), ok, "{today}");
        }
        assert_eq!(check_quota(&limited, 3), Err(Denied::QuotaExceeded));
        p.max_jobs_per_day = Some(0);
        assert!(check_quota(&principal(Role::Moderator, p, false), 0).is_err());
        // Admins are not limited.
        let admin = principal(Role::Admin, Policy::default(), false);
        assert_eq!(check_quota(&admin, 1_000_000), Ok(()));
    }

    #[test]
    fn denial_codes_are_distinct() {
        let all = [
            Denied::Disabled,
            Denied::AdminOnly,
            Denied::ActionNotAllowed,
            Denied::OutOfScope,
            Denied::DateBounds,
            Denied::QuotaExceeded,
        ];
        let codes: BTreeSet<_> = all.iter().map(|d| d.code()).collect();
        assert_eq!(codes.len(), all.len());
        assert!(all.iter().all(|d| !d.to_string().is_empty()));
    }
}
