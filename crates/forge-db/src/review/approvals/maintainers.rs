//! Who is Maintainer or above on a project now (ADR-0024 Amendment
//! 2026-12-04): the fact behind "a project's only Maintainer may change its
//! configuration paths" — forge-review decides it (`evaluate.rs`), this
//! reads it.
//!
//! Candidates are everyone a membership row could make Maintainer or Owner
//! on the project: its own members, the members of the ancestor groups of
//! its namespace, the owner of a personal namespace it sits in, and — for a
//! wiki project — the members of the project it belongs to (the wiki
//! inheritance of `roles::chain_role_columns`). An org binding never gives
//! more than Developer (ADR-0038 §2), so it adds no candidate. Each
//! candidate's role is then computed by the one role fold
//! ([`crate::roles::project_roles_on`]) and only active people are kept.
//!
//! Fail closed: more candidates than [`MAX_CANDIDATES`] is
//! [`MaintainersFact::Unknown`], never a short list (a short list could make
//! one person look like the only Maintainer).

use std::collections::BTreeSet;

use forge_core::ids::{ProjectId, UserId};
use forge_core::{Role, UserKind};
use sqlx::postgres::PgConnection;

use crate::query_error;
use crate::roles::{chain_cte, CAP};
use forge_errors::ForgeError;

/// The most candidates read; more is [`MaintainersFact::Unknown`].
pub const MAX_CANDIDATES: i64 = 200;

/// The active people who are Maintainer or above on a project now.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MaintainersFact {
    /// Every active person (`human`) with a native role of Maintainer or
    /// above.
    Known(BTreeSet<UserId>),
    /// Not read in full (`too_many_candidates`), or not read at all (the
    /// default: a decision built without this fact never takes the "only
    /// Maintainer" path).
    #[default]
    Unknown,
}

impl MaintainersFact {
    /// Whether `user` is the one and only Maintainer (or above).
    pub fn is_only(&self, user: UserId) -> bool {
        match self {
            Self::Known(set) => set.len() == 1 && set.contains(&user),
            Self::Unknown => false,
        }
    }
}

const CANDIDATES: &str = concat!(
    "WITH RECURSIVE ",
    chain_cte!("kind = 'project' AND owner_id = $1"),
    " SELECT DISTINCT user_id FROM ( \
       SELECT m.user_id FROM forge.project_members m \
         WHERE m.project_id = $1 AND m.role IN ('maintainer', 'owner') \
       UNION SELECT m.user_id FROM forge.project_members m \
         JOIN forge.project_wikis w ON w.project_id = m.project_id \
         WHERE w.wiki_project_id = $1 AND m.role IN ('maintainer', 'owner') \
       UNION SELECT g.user_id FROM forge.group_members g \
         JOIN chain c ON c.kind = 'group' AND g.group_id = c.owner_id \
         WHERE g.role IN ('maintainer', 'owner') \
       UNION SELECT c.owner_id FROM chain c WHERE c.kind = 'user' AND c.step = 2 \
     ) x ORDER BY user_id LIMIT $2"
);

/// The Maintainers of `project` on `conn` (module docs), without locking:
/// like the approvers' roles, the memberships are facts of the moment the
/// decision reads them.
pub(crate) async fn maintainers_on(
    conn: &mut PgConnection,
    project: ProjectId,
) -> Result<MaintainersFact, ForgeError> {
    let ids: Vec<i64> = sqlx::query_scalar(CANDIDATES)
        .bind(project.get())
        .bind(MAX_CANDIDATES + 1)
        .bind(CAP)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| query_error("review.maintainer_candidates", e))?;
    if ids.len() as i64 > MAX_CANDIDATES {
        return Ok(MaintainersFact::Unknown);
    }
    if ids.is_empty() {
        return Ok(MaintainersFact::Known(BTreeSet::new()));
    }
    let people: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM forge.users WHERE id = ANY($1) AND kind = $2")
            .bind(&ids)
            .bind(UserKind::Human.as_str())
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| query_error("review.maintainer_people", e))?;
    let users: Vec<UserId> = people.into_iter().map(UserId::new).collect();
    // `project_roles_on` gives inactive users no role.
    let roles = crate::roles::project_roles_on(&mut *conn, project, &users).await?;
    Ok(MaintainersFact::Known(
        roles
            .into_iter()
            .filter(|(_, role)| role.is_some_and(|r| r >= Role::Maintainer))
            .map(|(user, _)| user)
            .collect(),
    ))
}
