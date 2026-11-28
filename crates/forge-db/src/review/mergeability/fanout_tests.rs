//! The target push's fan-out puts the merge requests auto-merge is waiting
//! on first (merge load test 2026-11-28 §8, ADR-0037 Amendment
//! 2026-11-28): armed and prepared — `auto_merge_states` says `waiting
//! reason=mergeability_unknown` on the current head, in a project whose
//! mode acts — the oldest first; the other slots go to the most recently
//! updated, as before. The deferred ones stay `unchecked` and are swept.

use forge_core::ids::{MergeRequestId, ProjectId};
use forge_core::{MergeabilityStatus, PushRecord, PushUpdateKind, RequestId};

use super::tests::{as_user, drain, oid, open_at_a, open_to, push, pushed, queued_checks, web};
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

/// A job of `kind` for `payload` (synthetic; no dedup).
fn job(kind: &str, payload: serde_json::Value) -> crate::jobs::NewJob {
    crate::jobs::NewJob {
        kind: crate::jobs::JobKind::parse(kind).expect("kind"),
        payload,
        max_attempts: crate::jobs::MaxAttempts::DEFAULT,
        timeout: crate::jobs::JobTimeout::new(std::time::Duration::from_secs(30)).expect("timeout"),
        dedup_key: None,
        origin_request_id: RequestId::parse("req-priority").expect("id"),
        origin_event_seq: None,
    }
}

/// Merge load test 2026-11-28 §9 (ADR-0037 Amendment 2026-11-29): the
/// recheck of a merge request auto-merge waits on (the fan-out's `armed`
/// condition) is claimed before the queued prepares — even 200 enqueued
/// before it — and before every other recheck; the others keep their tier
/// behind the prepares.
#[tokio::test]
async fn an_armed_recheck_is_claimed_before_queued_prepares_and_other_rechecks() {
    let t = FreshDb::migrated().await;
    let (alice, web) = web(&t).await;
    let p = web.project_id;
    let idle = open_at_a(&t, alice, p, "idle", "main").await;
    let armed = open_at_a(&t, alice, p, "armed", "main").await;
    let stale = open_at_a(&t, alice, p, "stale", "main").await;
    auto_merge_state(&t, &armed, 'a', "waiting", AUTO_MERGE_WAITS_ON_MERGEABILITY).await;
    // Waiting on another head: not armed.
    auto_merge_state(&t, &stale, 'b', "waiting", AUTO_MERGE_WAITS_ON_MERGEABILITY).await;
    // Only the jobs below (opening wrote some of its own).
    t.exec_superuser("DELETE FROM forge.jobs").await;
    for n in 0..200_i64 {
        let _queued = crate::jobs::enqueue(
            &t.db,
            &job(
                PREPARE_JOB,
                serde_json::json!({ "merge_request_id": 100_000 + n }),
            ),
        )
        .await
        .expect("prepare");
    }
    let recheck = |mr: &StoredMergeRequest| {
        job(
            MERGEABILITY_JOB,
            serde_json::json!({ "merge_request_id": mr.id.get(), "check_seq": 1 }),
        )
    };
    for mr in [&idle, &armed, &stale] {
        let _queued = crate::jobs::enqueue(&t.db, &recheck(mr))
            .await
            .expect("recheck");
    }
    // Starvation-safe: a prepare ready for ten minutes goes even before
    // the armed recheck.
    t.exec_superuser(
        "UPDATE forge.jobs SET run_after = now() - interval '10 minutes' \
         WHERE kind = 'merge_request.prepare' AND payload ->> 'merge_request_id' = '100199'",
    )
    .await;
    let w = crate::jobs::WorkerId::generate();
    let kinds = [
        crate::jobs::JobKind::parse(PREPARE_JOB).expect("kind"),
        crate::jobs::JobKind::parse(MERGEABILITY_JOB).expect("kind"),
    ];
    let mut order: Vec<(String, Option<i64>)> = Vec::new();
    while let Some(claimed) = crate::jobs::claim(&t.db, &w, &kinds).await.expect("claim") {
        order.push((
            claimed.kind.as_str().to_owned(),
            claimed.payload["merge_request_id"].as_i64(),
        ));
    }
    assert_eq!(order.len(), 203);
    assert_eq!(
        order[0],
        (PREPARE_JOB.to_owned(), Some(100_199)),
        "the aged prepare first"
    );
    assert_eq!(
        order[1],
        (MERGEABILITY_JOB.to_owned(), Some(armed.id.get())),
        "then the armed recheck, before the 199 fresh prepares"
    );
    assert!(
        order[2..201].iter().all(|(k, _)| k == PREPARE_JOB),
        "then the prepares"
    );
    assert_eq!(
        order[201..],
        [
            (MERGEABILITY_JOB.to_owned(), Some(idle.id.get())),
            (MERGEABILITY_JOB.to_owned(), Some(stale.id.get())),
        ],
        "the other rechecks keep their tier"
    );
    t.drop_now().await;
}

/// An applied merge moving `refs/heads/main` from `old` to `new`
/// (synthetic; `mr` only names a row): inserted `queued` and moved
/// through its states as the guard allows; its id.
async fn applied_merge(t: &FreshDb, mr: &StoredMergeRequest, old: char, new: char) -> i64 {
    let mut su = t.superuser().await;
    let _replica = sqlx::query("SET session_replication_role = replica")
        .execute(&mut su)
        .await
        .expect("replica");
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO forge.merge_request_merges (merge_request_id, project_id, method, state, \
           requested_by, credential_kind, credential_id, request_id, head_sha, target_branch, \
           delete_source_branch) \
         VALUES ($1, $2, 'merge_commit', 'queued', 1, 'session', 1, 'req-landed', \
           repeat('a', 40), 'refs/heads/main', false) RETURNING id",
    )
    .bind(mr.id.get())
    .bind(mr.project_id.get())
    .fetch_one(&mut su)
    .await
    .expect("merge");
    for step in [
        "UPDATE forge.merge_request_merges SET state = 'prepared', \
         expected_old = repeat($2, 40), new_sha = repeat($3, 40) WHERE id = $1",
        "UPDATE forge.merge_request_merges SET state = 'executing', executing_at = now() \
         WHERE id = $1 AND $2 <> $3",
        "UPDATE forge.merge_request_merges SET state = 'applied', finished_at = now() \
         WHERE id = $1 AND $2 <> $3",
    ] {
        let _done = sqlx::query(step)
            .bind(id)
            .bind(old.to_string())
            .bind(new.to_string())
            .execute(&mut su)
            .await
            .expect("merge state");
    }
    id
}

/// Stand-in for merge `merge_id`'s own `repository.pushed` (tx2 writes it
/// with the dedup key `merge_pushed:<merge_id>`): a marker event with that
/// key right after the newest push, of a type this subscriber passes over
/// (events are append-only: the push's own key cannot be changed).
async fn is_merge_event(t: &FreshDb, merge_id: i64) {
    t.exec_superuser(&format!(
        "INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, \
           details) VALUES ('system', 'merge_request.merged', 'succeeded', 'project', \
           'req-marker', '{{}}'); \
         INSERT INTO forge.events (event_id, event_type, schema_version, aggregate_type, \
           aggregate_id, project_id, actor_kind, request_id, dedup_key, payload) \
         SELECT gen_random_uuid(), 'merge_request.updated', 1, aggregate_type, aggregate_id, \
           project_id, 'system', 'req-marker', 'merge_pushed:{merge_id}', '{{}}' \
         FROM forge.events WHERE id = \
           (SELECT max(id) FROM forge.events WHERE event_type = 'repository.pushed')"
    ))
    .await;
}

/// The check seq of each of `mrs`.
async fn seqs(t: &FreshDb, mrs: &[&StoredMergeRequest]) -> Vec<i64> {
    let mut out = Vec::new();
    for mr in mrs {
        let row = mergeability_written(&t.db, mr.id)
            .await
            .expect("read")
            .expect("row");
        out.push(row.check_seq);
    }
    out
}

/// A push of `refs/heads/main` from `old` to `new`.
async fn push_main_from(
    t: &FreshDb,
    alice: forge_core::ids::UserId,
    repo: forge_core::RepoId,
    req: &str,
    (old, new): (char, char),
) {
    let mut update = pushed("refs/heads/main", PushUpdateKind::FastForward);
    update.old = oid(old);
    update.new = oid(new);
    push(
        t,
        alice,
        req,
        &PushRecord {
            repository_id: repo,
            updates: vec![update],
        },
    )
    .await;
}

/// Merge load test 2026-11-28 §9 item 4 (ADR-0037 Amendment 2026-11-29):
/// a batch of three merges lands as three `repository.pushed` events
/// (a→b, b→c, c→d), but the target fans out once — on the event of the
/// batch's final tip; an event whose tip an applied merge already
/// continues from requests nothing. A later push with no successor fans
/// out as before.
#[tokio::test]
async fn a_multi_merge_landing_fans_out_once() {
    let t = FreshDb::migrated().await;
    let (alice, web) = web(&t).await;
    let p = web.project_id;
    let repo = web.repository_id;
    let subscriber = MergeRequestRefresh::new(50);
    subscribers::register(&t.db, &subscriber, Start::Head)
        .await
        .expect("register");
    let mut landed = Vec::new();
    for name in ["l1", "l2", "l3"] {
        landed.push(open_at_a(&t, alice, p, name, "release").await);
    }
    let x = open_at_a(&t, alice, p, "x", "main").await;
    let y = open_at_a(&t, alice, p, "y", "main").await;
    // One push to settle the seqs everyone starts from.
    push_main(&t, alice, repo, "req-push-start").await;
    drain(&t, &subscriber).await;
    let start = seqs(&t, &[&x, &y]).await;
    // The batch: three merges committed together, then their events.
    let steps = [('a', 'b'), ('b', 'c'), ('c', 'd')];
    let mut merges = Vec::new();
    for (mr, (old, new)) in landed.iter().zip(steps) {
        merges.push(applied_merge(&t, mr, old, new).await);
    }
    for (i, (step, merge)) in steps.into_iter().zip(&merges).enumerate() {
        push_main_from(&t, alice, repo, &format!("req-batch-{i}"), step).await;
        is_merge_event(&t, *merge).await;
    }
    drain(&t, &subscriber).await;
    let after = seqs(&t, &[&x, &y]).await;
    assert_eq!(
        after,
        start.iter().map(|s| s + 1).collect::<Vec<_>>(),
        "one fan-out for the landing"
    );
    let mut expected = vec![(x.id.get(), after[0]), (y.id.get(), after[1])];
    expected.sort_unstable();
    assert_eq!(
        queued_checks(&t).await,
        expected,
        "one queued recheck each, of the final tip"
    );
    // A direct push past the batch: no applied merge continues from `e`.
    push_main_from(&t, alice, repo, "req-push-after", ('d', 'e')).await;
    drain(&t, &subscriber).await;
    assert_eq!(
        seqs(&t, &[&x, &y]).await,
        after.iter().map(|s| s + 1).collect::<Vec<_>>(),
        "a push without a successor fans out"
    );
    // A force push back to `b`: the merge that once moved on from `b`
    // landed before this push, so the push fans out.
    let mut back = pushed("refs/heads/main", PushUpdateKind::Force);
    back.old = oid('e');
    back.new = oid('b');
    push(
        &t,
        alice,
        "req-push-back",
        &PushRecord {
            repository_id: repo,
            updates: vec![back],
        },
    )
    .await;
    drain(&t, &subscriber).await;
    assert_eq!(
        seqs(&t, &[&x, &y]).await,
        after.iter().map(|s| s + 2).collect::<Vec<_>>(),
        "a push back to an old tip fans out"
    );
    t.drop_now().await;
}

/// Merge load test 2026-11-29 (mload6): a merge request with no version
/// yet (its prepare job has not run) has no head to check — a check would
/// only store `check_failed reason=no_version` and warn. A target push
/// neither requests nor defers it (prepare requests its first check after
/// the version), and the sweep does not request it; it never takes a slot
/// of the fan-out cap from a prepared one.
#[tokio::test]
async fn a_target_push_skips_merge_requests_with_no_version() {
    let t = FreshDb::migrated().await;
    let (alice, web) = web(&t).await;
    let p = web.project_id;
    let subscriber = MergeRequestRefresh::new(1);
    subscribers::register(&t.db, &subscriber, Start::Head)
        .await
        .expect("register");
    let older = open_at_a(&t, alice, p, "older", "main").await;
    let prepared = open_at_a(&t, alice, p, "prepared", "main").await;
    // Opened last (the most recently updated), no version.
    let bare = open_to(&t, alice, p, "bare", "main").await;

    push_main(&t, alice, web.repository_id, "req-push-nover").await;
    drain(&t, &subscriber).await;
    assert_eq!(
        queued_ids(&t).await,
        ids(&[&prepared]),
        "the cap's slot goes to a prepared merge request"
    );
    assert_eq!(status(&t, older.id).await, MergeabilityStatus::Unchecked);
    assert_eq!(
        mergeability_written(&t.db, bare.id).await.expect("read"),
        None,
        "no version: neither requested nor deferred"
    );
    let swept = sweep_unchecked(
        &t.db,
        10,
        &RequestId::parse("req-sweep-nover").expect("request id"),
    )
    .await
    .expect("sweep");
    let swept: Vec<i64> = swept.iter().map(|(mr, _)| mr.get()).collect();
    assert_eq!(swept, ids(&[&older]), "the sweep skips it too");
    t.drop_now().await;
}
