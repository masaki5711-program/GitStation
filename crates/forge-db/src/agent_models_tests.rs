//! A person's agent models against a migrated database (plan 16 §11.3
//! P2): versions are append-only, a model changes only its archive (once),
//! two saves of the same next version are one success and one
//! FG-AGENT-0023, and every read and write is the owner's.

use forge_core::{RequestId, UserId};
use forge_errors::ErrorCode;
use serde_json::json;

use super::*;
use crate::change::{Actor, ChangeContext};
use crate::test_support::*;
use crate::users::{self, NewUser};

const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
const DIGEST_2: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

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

fn sqlstate(e: &sqlx::Error) -> String {
    e.as_database_error()
        .and_then(|d| d.code())
        .map(|c| c.into_owned())
        .unwrap_or_default()
}

/// One statement as forge_app with an audit row of the model, committed.
async fn app_audited(t: &FreshDb, model: i64, sql: &str) -> Result<(), sqlx::Error> {
    let mut tx = t.db.write_pool().begin().await.expect("begin");
    sqlx::raw_sql(sql).execute(&mut *tx).await?;
    sqlx::raw_sql(&format!(
        "INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, resource_id, \
         request_id) VALUES ('system', 'probe.changed', 'succeeded', 'agent_model', {model}, 'r-probe')"
    ))
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

fn selection() -> serde_json::Value {
    json!([{"slug": "claude-code-v2", "version": "1.0.0", "selected_by": "user", "reason": null}])
}

#[tokio::test]
async fn a_model_is_created_with_its_first_version_and_audited() {
    let t = FreshDb::migrated().await;
    let olga = person(&t, "olga").await;
    let (source, sel) = (json!({"selection": []}), selection());
    let first = NewModelVersion {
        source: &source,
        selection: &sel,
        lock_digest: DIGEST,
        community: false,
    };
    let id = create(
        &t.db,
        &ctx(olga, "req-create"),
        olga,
        "Rust backend",
        &first,
    )
    .await
    .expect("create");
    let m = model(&t.db, olga, id).await.expect("read").expect("there");
    assert_eq!(m.owner_user_id, olga.get());
    assert_eq!(m.latest_version, 1);
    assert_eq!(m.latest_lock_digest.as_deref(), Some(DIGEST));
    let rows = t
        .json_rows(&format!(
            "SELECT action, resource_type, resource_id FROM forge.audit_log \
             WHERE resource_type = 'agent_model' AND resource_id = {id}"
        ))
        .await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["action"], "agent_model.created");
    assert_eq!(list(&t.db, olga, false).await.expect("list").len(), 1);
    t.drop_now().await;
}

#[tokio::test]
async fn concurrent_save_of_same_version_conflicts() {
    let t = FreshDb::migrated().await;
    let olga = person(&t, "olga").await;
    let (source, sel) = (json!({}), selection());
    let v = NewModelVersion {
        source: &source,
        selection: &sel,
        lock_digest: DIGEST,
        community: false,
    };
    let id = create(&t.db, &ctx(olga, "req-create"), olga, "m", &v)
        .await
        .expect("create");
    let next = NewModelVersion {
        lock_digest: DIGEST_2,
        community: false,
        ..v
    };
    // Two saves that both saw version 1, on two real connections: the
    // first (a raw transaction) holds version 2 uncommitted while the
    // second passes its check and waits on the unique key; the first
    // commits, the second is `raced` — never two versions 2.
    let mut first = t.db.write_pool().begin().await.expect("begin");
    sqlx::raw_sql(&format!(
        "INSERT INTO forge.agent_model_versions (model_id, version, source, selection, \
         lock_digest) VALUES ({id}, 2, '{{}}', '{sel}', '{DIGEST_2}'); \
         INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, resource_id, \
         request_id) VALUES ('system', 'probe.saved', 'succeeded', 'agent_model', {id}, 'r-first')"
    ))
    .execute(&mut *first)
    .await
    .expect("first save");
    let ctx_b = ctx(olga, "req-save-b");
    let commit_when_blocked = async {
        let mut su = t.superuser().await;
        for _ in 0..500 {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
                 AND wait_event_type = 'Lock' \
                 AND query LIKE 'INSERT INTO forge.agent_model_versions%'",
            )
            .fetch_one(&mut su)
            .await
            .expect("activity");
            if waiting > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        first.commit().await
    };
    let (second, committed) = tokio::join!(
        save_version(&t.db, &ctx_b, olga, id, 1, &next),
        commit_when_blocked,
    );
    committed.expect("first commits");
    let lost = second.expect_err("the second save loses");
    assert_eq!(lost.code(), ErrorCode::AgentModelVersionConflict);
    assert!(
        lost.context()
            .iter()
            .any(|(k, v)| *k == "reason" && v == "raced"),
        "{lost:?}"
    );
    // A save from an older view is stale.
    let err = save_version(&t.db, &ctx(olga, "req-save-c"), olga, id, 1, &next)
        .await
        .expect_err("stale");
    assert_eq!(err.code(), ErrorCode::AgentModelVersionConflict);
    assert!(err
        .context()
        .iter()
        .any(|(k, v)| *k == "reason" && v == "stale"));
    assert_eq!(versions(&t.db, olga, id).await.expect("versions").len(), 2);
    t.drop_now().await;
}

#[tokio::test]
async fn another_persons_model_is_not_found_and_archive_is_final() {
    let t = FreshDb::migrated().await;
    let olga = person(&t, "olga").await;
    let dave = person(&t, "dave").await;
    let (source, sel) = (json!({}), selection());
    let v = NewModelVersion {
        source: &source,
        selection: &sel,
        lock_digest: DIGEST,
        community: false,
    };
    let id = create(&t.db, &ctx(olga, "req-create"), olga, "m", &v)
        .await
        .expect("create");
    let err = save_version(&t.db, &ctx(dave, "req-dave"), dave, id, 1, &v)
        .await
        .expect_err("not dave's");
    assert_eq!(err.code(), ErrorCode::NotFound);
    let err = archive(&t.db, &ctx(dave, "req-dave-archive"), dave, id)
        .await
        .expect_err("not dave's");
    assert_eq!(err.code(), ErrorCode::NotFound);
    // Every read is the owner's: dave sees nothing of olga's model.
    assert_eq!(owner_of(&t.db, id).await.expect("owner"), Some(olga));
    assert_eq!(model(&t.db, dave, id).await.expect("read"), None);
    assert!(versions(&t.db, dave, id).await.expect("read").is_empty());
    assert_eq!(version(&t.db, dave, id, 1).await.expect("read"), None);
    assert!(version(&t.db, olga, id, 1).await.expect("read").is_some());
    assert!(archive(&t.db, &ctx(olga, "req-archive"), olga, id)
        .await
        .expect("archive"));
    assert!(!archive(&t.db, &ctx(olga, "req-archive-2"), olga, id)
        .await
        .expect("again"));
    assert!(list(&t.db, olga, false).await.expect("list").is_empty());
    assert_eq!(list(&t.db, olga, true).await.expect("list").len(), 1);
    // An archived model takes no new version.
    let err = save_version(&t.db, &ctx(olga, "req-save"), olga, id, 1, &v)
        .await
        .expect_err("archived");
    assert_eq!(err.code(), ErrorCode::AgentModelVersionConflict);
    t.drop_now().await;
}

#[tokio::test]
async fn agent_model_versions_update_and_delete_refused() {
    let t = FreshDb::migrated().await;
    let olga = person(&t, "olga").await;
    let (source, sel) = (json!({}), selection());
    let v = NewModelVersion {
        source: &source,
        selection: &sel,
        lock_digest: DIGEST,
        community: false,
    };
    let id = create(&t.db, &ctx(olga, "req-create"), olga, "m", &v)
        .await
        .expect("create");
    // forge_app has neither UPDATE nor DELETE on versions; a superuser is
    // stopped by the guard.
    for sql in [
        format!("UPDATE forge.agent_model_versions SET lock_digest = '{DIGEST_2}' WHERE model_id = {id}"),
        format!("DELETE FROM forge.agent_model_versions WHERE model_id = {id}"),
        format!("DELETE FROM forge.agent_models WHERE id = {id}"),
        format!("UPDATE forge.agent_models SET name = 'other' WHERE id = {id}"),
    ] {
        let err = app_audited(&t, id, &sql).await.expect_err("refused");
        assert!(
            matches!(sqlstate(&err).as_str(), "42501" | "XF001"),
            "{sql}: {err}"
        );
        let mut su = t.superuser().await;
        let err = sqlx::raw_sql(&sql)
            .execute(&mut su)
            .await
            .expect_err("guarded");
        assert_eq!(sqlstate(&err), "XF001", "{sql}: {err}");
    }
    // The archive is the one change, and it is set once.
    app_audited(
        &t,
        id,
        &format!("UPDATE forge.agent_models SET archived_at = now() WHERE id = {id}"),
    )
    .await
    .expect("archive");
    let err = app_audited(
        &t,
        id,
        &format!("UPDATE forge.agent_models SET archived_at = NULL WHERE id = {id}"),
    )
    .await
    .expect_err("set once");
    assert_eq!(sqlstate(&err), "XF001", "{err}");
    t.drop_now().await;
}

#[tokio::test]
async fn the_models_per_owner_are_capped_and_all_listed() {
    let t = FreshDb::migrated().await;
    let olga = person(&t, "olga").await;
    // The cap is reached by rows written directly (one audited statement);
    // the next create through the module is refused.
    let mut su = t.superuser().await;
    sqlx::raw_sql(&format!(
        "WITH m AS (INSERT INTO forge.agent_models (owner_user_id, name) \
         SELECT {}, 'm' || g FROM generate_series(1, {MAX_MODELS}) AS g RETURNING id) \
         INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, \
         resource_id, request_id) \
         SELECT 'system', 'probe.filled', 'succeeded', 'agent_model', id, 'r-fill' FROM m",
        olga.get()
    ))
    .execute(&mut su)
    .await
    .expect("fill");
    let (source, sel) = (json!({}), selection());
    let v = NewModelVersion {
        source: &source,
        selection: &sel,
        lock_digest: DIGEST,
        community: false,
    };
    let err = create(&t.db, &ctx(olga, "req-over"), olga, "one more", &v)
        .await
        .expect_err("capped");
    assert_eq!(err.code(), ErrorCode::AgentModelLimitReached);
    assert!(err
        .context()
        .iter()
        .any(|(k, v)| *k == "limit" && v == &MAX_MODELS.to_string()));
    // Nothing is dropped from the list: every model is in it.
    let listed = list(&t.db, olga, true).await.expect("list");
    assert_eq!(listed.len(), usize::try_from(MAX_MODELS).expect("fits"));
    // Another person is not affected.
    let dave = person(&t, "dave").await;
    create(&t.db, &ctx(dave, "req-dave"), dave, "m", &v)
        .await
        .expect("dave creates");
    t.drop_now().await;
}

/// Plan 16 §11.5 P4 (review LOW): a save that pins a community part reads
/// the policy under its shared lock: refused while forbidden, nothing
/// written; a save without one is not affected.
#[tokio::test]
async fn a_community_save_is_refused_while_forbidden() {
    let t = FreshDb::migrated().await;
    let olga = person(&t, "olga").await;
    let (source, sel) = (json!({}), selection());
    let (changed, _) =
        crate::agent_policy::set_community_policy(&t.db, &ctx(olga, "req-forbid"), olga, true)
            .await
            .expect("forbid");
    assert!(changed);
    let community = NewModelVersion {
        source: &source,
        selection: &sel,
        lock_digest: DIGEST,
        community: true,
    };
    let err = create(&t.db, &ctx(olga, "req-c"), olga, "Notes", &community)
        .await
        .expect_err("refused");
    assert_eq!(err.code(), ErrorCode::CommunityPartsDisabled);
    assert!(list(&t.db, olga, true).await.expect("list").is_empty());
    let official = NewModelVersion {
        community: false,
        ..community
    };
    let id = create(&t.db, &ctx(olga, "req-o"), olga, "Plain", &official)
        .await
        .expect("create");
    let err = save_version(&t.db, &ctx(olga, "req-v"), olga, id, 1, &community)
        .await
        .expect_err("refused");
    assert_eq!(err.code(), ErrorCode::CommunityPartsDisabled);
    t.drop_now().await;
}
