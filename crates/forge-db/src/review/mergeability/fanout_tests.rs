//! The target push's fan-out puts the merge requests auto-merge is waiting
//! on first (merge load test 2026-11-28 §8, ADR-0037 Amendment
//! 2026-11-28): armed and prepared — `auto_merge_states` says `waiting
//! reason=mergeability_unknown` on the current head, in a project whose
//! mode acts — the oldest first; the other slots go to the most recently
//! updated, as before. The deferred ones stay `unchecked` and are swept.

use forge_core::ids::{MergeRequestId, ProjectId};
use forge_core::{MergeabilityStatus, PushRecord, PushUpdateKind, RequestId};

use super::tests::{as_user, drain, open_at_a, push, pushed, queued_checks, web};
use crate::review::*;
use crate::subscribers::{self, Start};
use crate::test_support::*;

/// Auto-merge recorded `state` / `reason` for `mr` on `head` (synthetic).
async fn auto_merge_state(
    t: &FreshDb,
    mr: &StoredMergeRequest,
    head: char,
    state: &str,
    reason: &str,
) {
    let _done = sqlx::query(
        "INSERT INTO forge.auto_merge_states \
         (merge_request_id, project_id, head_sha, state, reason, request_id) \
         VALUES ($1, $2, $3, $4, $5, 'req-auto-merge')",
    )
    .bind(mr.id.get())
    .bind(mr.project_id.get())
    .bind(head.to_string().repeat(40))
    .bind(state)
    .bind(reason)
    .execute(&mut t.superuser().await)
    .await
    .expect("auto-merge state");
}

async fn set_mode(t: &FreshDb, project: ProjectId, mode: &str) {
    let _done = sqlx::query(
        "INSERT INTO forge.project_auto_merge (project_id, mode) VALUES ($1, $2) \
         ON CONFLICT (project_id) DO UPDATE SET mode = EXCLUDED.mode",
    )
    .bind(project.get())
    .bind(mode)
    .execute(&mut t.superuser().await)
    .await
    .expect("mode");
}

async fn push_main(
    t: &FreshDb,
    alice: forge_core::ids::UserId,
    repo: forge_core::RepoId,
    req: &str,
) {
    push(
        t,
        alice,
        req,
        &PushRecord {
            repository_id: repo,
            updates: vec![pushed("refs/heads/main", PushUpdateKind::FastForward)],
        },
    )
    .await;
}

fn ids(mrs: &[&StoredMergeRequest]) -> Vec<i64> {
    let mut ids: Vec<i64> = mrs.iter().map(|m| m.id.get()).collect();
    ids.sort_unstable();
    ids
}

async fn queued_ids(t: &FreshDb) -> Vec<i64> {
    queued_checks(t)
        .await
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

async fn status(t: &FreshDb, mr: MergeRequestId) -> MergeabilityStatus {
    mergeability_written(&t.db, mr)
        .await
        .expect("read")
        .expect("row")
        .status
}

async fn check_failed(t: &FreshDb, mr: MergeRequestId) {
    t.exec_superuser(&format!(
        "INSERT INTO forge.merge_request_mergeability          (merge_request_id, project_id, status, reason)          SELECT id, project_id, 'check_failed', 'target_missing'          FROM forge.merge_requests WHERE id = {}          ON CONFLICT (merge_request_id) DO UPDATE SET status = 'check_failed',          reason = 'target_missing'",
        mr.get()
    ))
    .await;
    assert_eq!(status(t, mr).await, MergeabilityStatus::CheckFailed);
}

/// An armed old merge request is checked by the next landing even with
/// more newer open merge requests than the fan-out cap; the rest of the
/// slots go to the newest, the others are deferred (`unchecked`) and the
/// sweep requests them. With the project's auto-merge off, nothing is
/// armed: the newest, as before.
#[tokio::test]
async fn an_armed_old_merge_request_is_checked_before_newer_ones() {
    let t = FreshDb::migrated().await;
    let (alice, web) = web(&t).await;
    let p = web.project_id;
    let subscriber = MergeRequestRefresh::new(3);
    subscribers::register(&t.db, &subscriber, Start::Head)
        .await
        .expect("register");
    // Oldest first; each is on head `a`.
    let idle = open_at_a(&t, alice, p, "idle", "main").await;
    let armed = open_at_a(&t, alice, p, "armed", "main").await;
    let approvals = open_at_a(&t, alice, p, "approvals", "main").await;
    let stale = open_at_a(&t, alice, p, "stale", "main").await;
    let failed = open_at_a(&t, alice, p, "failed", "main").await;
    let n1 = open_at_a(&t, alice, p, "n1", "main").await;
    let n2 = open_at_a(&t, alice, p, "n2", "main").await;
    let armed_late = open_at_a(&t, alice, p, "armed-late", "main").await;
    auto_merge_state(&t, &armed, 'a', "waiting", AUTO_MERGE_WAITS_ON_MERGEABILITY).await;
    auto_merge_state(
        &t,
        &armed_late,
        'a',
        "waiting",
        AUTO_MERGE_WAITS_ON_MERGEABILITY,
    )
    .await;
    // Waiting for something else, or decided on another head: not armed.
    auto_merge_state(&t, &approvals, 'a', "waiting", "approvals_missing").await;
    auto_merge_state(&t, &stale, 'b', "waiting", AUTO_MERGE_WAITS_ON_MERGEABILITY).await;
    // Its check ended (`check_failed`): this push is not what it waits on.
    auto_merge_state(
        &t,
        &failed,
        'a',
        "waiting",
        AUTO_MERGE_WAITS_ON_MERGEABILITY,
    )
    .await;
    check_failed(&t, failed.id).await;

    push_main(&t, alice, web.repository_id, "req-push-main-1").await;
    drain(&t, &subscriber).await;
    assert_eq!(
        queued_ids(&t).await,
        ids(&[&armed, &armed_late, &n2]),
        "both armed ones, then the newest"
    );
    for deferred in [&idle, &approvals, &stale, &failed, &n1] {
        assert_eq!(
            status(&t, deferred.id).await,
            MergeabilityStatus::Unchecked,
            "deferred {}",
            deferred.id.get()
        );
    }
    // Never lost: the sweep requests every deferred one.
    let swept = sweep_unchecked(
        &t.db,
        10,
        &RequestId::parse("req-sweep").expect("request id"),
    )
    .await
    .expect("sweep");
    let mut swept: Vec<i64> = swept.iter().map(|(mr, _)| mr.get()).collect();
    swept.sort_unstable();
    assert_eq!(swept, ids(&[&idle, &approvals, &stale, &failed, &n1]));

    // Auto-merge off: nothing is armed, the newest three as before (the
    // sweep's queued checks of the others are superseded by the deferral).
    set_mode(&t, p, "off").await;
    push_main(&t, alice, web.repository_id, "req-push-main-2").await;
    drain(&t, &subscriber).await;
    assert_eq!(queued_ids(&t).await, ids(&[&n1, &n2, &armed_late]));
    t.drop_now().await;
}

/// More armed merge requests than the cap: the oldest first (fairness),
/// the youngest armed one is deferred with the others.
#[tokio::test]
async fn armed_merge_requests_past_the_cap_go_oldest_first() {
    let t = FreshDb::migrated().await;
    let (alice, web) = web(&t).await;
    let p = web.project_id;
    let subscriber = MergeRequestRefresh::new(2);
    subscribers::register(&t.db, &subscriber, Start::Head)
        .await
        .expect("register");
    let a1 = open_at_a(&t, alice, p, "a1", "main").await;
    let a2 = open_at_a(&t, alice, p, "a2", "main").await;
    let a3 = open_at_a(&t, alice, p, "a3", "main").await;
    let newest = open_at_a(&t, alice, p, "newest", "main").await;
    for mr in [&a1, &a2, &a3] {
        auto_merge_state(&t, mr, 'a', "waiting", AUTO_MERGE_WAITS_ON_MERGEABILITY).await;
    }
    // `a3` is touched last: still behind the older armed ones.
    let _done = edit_mr_decided(
        &t.db,
        &as_user(alice, "req-touch"),
        p,
        a3.iid,
        alice,
        &MergeRequestPatch {
            title: Some("Touched".to_owned()),
            ..MergeRequestPatch::default()
        },
        |_| Ok(()),
    )
    .await
    .expect("touch");
    push_main(&t, alice, web.repository_id, "req-push-main").await;
    drain(&t, &subscriber).await;
    assert_eq!(queued_ids(&t).await, ids(&[&a1, &a2]));
    for deferred in [&a3, &newest] {
        assert_eq!(status(&t, deferred.id).await, MergeabilityStatus::Unchecked);
    }
    t.drop_now().await;
}

/// An emergency stop (the project's, then the instance's) arms nothing:
/// the newest, as before.
#[tokio::test]
async fn an_emergency_stop_arms_nothing() {
    let t = FreshDb::migrated().await;
    let (alice, web) = web(&t).await;
    let p = web.project_id;
    let subscriber = MergeRequestRefresh::new(1);
    subscribers::register(&t.db, &subscriber, Start::Head)
        .await
        .expect("register");
    let armed = open_at_a(&t, alice, p, "armed", "main").await;
    let newest = open_at_a(&t, alice, p, "newest", "main").await;
    auto_merge_state(&t, &armed, 'a', "waiting", AUTO_MERGE_WAITS_ON_MERGEABILITY).await;
    push_main(&t, alice, web.repository_id, "req-push-0").await;
    drain(&t, &subscriber).await;
    assert_eq!(queued_ids(&t).await, ids(&[&armed]), "armed, not stopped");
    t.exec_superuser(&format!(
        "INSERT INTO forge.project_auto_merge (project_id, mode, stopped_at)          VALUES ({}, 'full', now())",
        p.get()
    ))
    .await;
    push_main(&t, alice, web.repository_id, "req-push-1").await;
    drain(&t, &subscriber).await;
    assert_eq!(queued_ids(&t).await, ids(&[&newest]), "project stop");
    t.exec_superuser(&format!(
        "UPDATE forge.project_auto_merge SET stopped_at = NULL WHERE project_id = {}",
        p.get()
    ))
    .await;
    t.exec_superuser("UPDATE forge.auto_merge_instance SET stopped_at = now()")
        .await;
    push_main(&t, alice, web.repository_id, "req-push-2").await;
    drain(&t, &subscriber).await;
    assert_eq!(queued_ids(&t).await, ids(&[&newest]), "instance stop");
    t.drop_now().await;
}
