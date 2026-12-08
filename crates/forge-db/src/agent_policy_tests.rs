//! The instance's community-part policy against a migrated database (plan
//! 16 §11.5 P4): the default is allowed, a change is one audited row and
//! the same value again writes nothing, the rows are append-only.

use forge_core::{RequestId, UserId};

use super::*;
use crate::change::{Actor, ChangeContext};
use crate::test_support::*;
use crate::users::{self, NewUser};

fn ctx(user: UserId, request: &str) -> ChangeContext {
    ChangeContext::new(Actor::User(user), RequestId::parse(request).expect("id"))
}

async fn person(t: &FreshDb, name: &str) -> UserId {
    users::create(
        &t.db,
        &ChangeContext::new(
            Actor::System,
            RequestId::parse(&format!("req-user-{name}")).expect("id"),
        ),
        &NewUser::human(name, name, &format!("{name}@example.test")),
    )
    .await
    .expect("user")
    .user_id
}

async fn audit_rows(t: &FreshDb) -> Vec<(i64, serde_json::Value)> {
    sqlx::query_as(
        "SELECT resource_id, details FROM forge.audit_log \
         WHERE action = 'agent_community_policy.changed' ORDER BY id",
    )
    .fetch_all(t.db.write_pool())
    .await
    .expect("audit")
}

#[tokio::test]
async fn the_policy_defaults_to_allowed_and_each_change_is_audited_once() {
    let t = FreshDb::migrated().await;
    let ada = person(&t, "ada").await;
    let none = community_policy(&t.db).await.expect("read");
    assert_eq!(none, CommunityPolicy::default());
    assert!(!none.forbidden);

    // Allowed again while allowed: nothing written.
    let (changed, p) = set_community_policy(&t.db, &ctx(ada, "req-p0"), ada, false)
        .await
        .expect("noop");
    assert!(!changed);
    assert!(!p.forbidden);
    assert!(audit_rows(&t).await.is_empty());

    let (changed, p) = set_community_policy(&t.db, &ctx(ada, "req-p1"), ada, true)
        .await
        .expect("forbid");
    assert!(changed);
    assert!(p.forbidden);
    assert_eq!(p.changed_by, Some(ada));
    let read = community_policy(&t.db).await.expect("read");
    assert!(read.forbidden);
    assert_eq!(read.changed_by, Some(ada));
    assert!(read.changed_at.is_some());

    // The same value again: unchanged, no second row.
    let (changed, _) = set_community_policy(&t.db, &ctx(ada, "req-p2"), ada, true)
        .await
        .expect("again");
    assert!(!changed);
    let (changed, _) = set_community_policy(&t.db, &ctx(ada, "req-p3"), ada, false)
        .await
        .expect("allow");
    assert!(changed);
    assert!(!community_policy(&t.db).await.expect("read").forbidden);

    let rows = audit_rows(&t).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].1["forbidden"], true);
    assert_eq!(rows[0].1["previous"], false);
    assert_eq!(rows[1].1["forbidden"], false);
}

#[tokio::test]
async fn policy_changes_are_append_only() {
    let t = FreshDb::migrated().await;
    let ada = person(&t, "ada").await;
    set_community_policy(&t.db, &ctx(ada, "req-p1"), ada, true)
        .await
        .expect("forbid");
    for sql in [
        "UPDATE forge.agent_community_policy_changes SET forbidden = false",
        "DELETE FROM forge.agent_community_policy_changes",
    ] {
        let err = sqlx::raw_sql(sql)
            .execute(t.db.write_pool())
            .await
            .expect_err(sql);
        let code = err
            .as_database_error()
            .and_then(|d| d.code())
            .map(|c| c.into_owned())
            .unwrap_or_default();
        // forge_app has neither privilege (42501); the guard refuses the
        // owner too (XF001).
        assert!(code == "42501" || code == "XF001", "{sql}: {code}");
    }
    // An insert without its audit row is refused at commit.
    let err = sqlx::raw_sql(&format!(
        "INSERT INTO forge.agent_community_policy_changes (forbidden, changed_by) \
         VALUES (false, {})",
        ada.get()
    ))
    .execute(t.db.write_pool())
    .await
    .expect_err("unaudited insert");
    assert!(err.as_database_error().is_some(), "{err}");
    assert!(community_policy(&t.db).await.expect("read").forbidden);
}

#[tokio::test]
async fn no_community_version_is_counted_on_a_fresh_database() {
    let t = FreshDb::migrated().await;
    assert_eq!(published_community_versions(&t.db).await.expect("count"), 0);
}
