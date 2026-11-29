//! Lock order of [`record_scan`] against the review commands (merge load
//! test 2026-11-29, handoff §12): a review command (the auto-merge's
//! enqueue, a reopen, a retarget) locks the project row `FOR UPDATE`
//! first (`review::commands::facts`), then the merge request `FOR
//! UPDATE`, then (a reopen or retarget) the scan row. The scan's pair
//! insert takes `FOR KEY SHARE` on both merge requests and then on the
//! project through its foreign keys; taken in that order it held a merge
//! request the command wanted next while it waited for the command's
//! project — `FG-DB-0002 query=review.conflict_pair_create reason=deadlock`
//! in the worker and `FG-REVIEW-0028` (`projects.update.lock`) in the
//! auto-merge, once per run.
//!
//! The test holds the command's first lock in a fixture transaction,
//! starts the record, waits until it waits on a lock, then takes the
//! command's next locks: they must be granted, and the record must finish
//! once the fixture commits.

#![allow(clippy::expect_used, clippy::unwrap_used)] // tests may fail loudly

use std::time::Duration;

use forge_core::{ObjectId, RefName, RequestId};

use super::*;
use crate::change::{Actor, ChangeContext};
use crate::projects::{self, NewProject};
use crate::review::{open_mr_decided, record_mr_version, NewMergeRequest, StoredMergeRequest};
use crate::test_support::FreshDb;
use crate::users::{self, NewUser};

fn oid(c: char) -> ObjectId {
    ObjectId::parse(&c.to_string().repeat(40)).expect("oid")
}

fn system(request: &str) -> ChangeContext {
    ChangeContext::new(Actor::System, RequestId::parse(request).expect("id"))
}

async fn open(
    t: &FreshDb,
    project: forge_core::ProjectId,
    alice: forge_core::UserId,
    source: &str,
    head: char,
) -> StoredMergeRequest {
    let new = NewMergeRequest {
        title: format!("Merge {source}"),
        description: "synthetic".to_owned(),
        source_branch: RefName::parse(&format!("refs/heads/{source}")).expect("ref"),
        target_branch: RefName::parse("refs/heads/main").expect("ref"),
        draft: false,
    };
    let as_alice = ChangeContext::new(
        Actor::User(alice),
        RequestId::parse(&format!("req-slo-open-{source}")).expect("id"),
    );
    let (mr, ()) = open_mr_decided(&t.db, &as_alice, project, alice, &new, |_| Ok(()))
        .await
        .expect("open");
    record_mr_version(
        &t.db,
        &system(&format!("req-slo-v-{source}")),
        mr.id,
        &oid(head),
        None,
    )
    .await
    .expect("version");
    mr
}

/// `record_scan` (the conflict scan job) against a review command on the
/// scanned merge request: the command holds the project, then locks the
/// merge request and its scan row; the record writes a pair referencing
/// both merge requests and the project.
#[tokio::test]
async fn a_scan_recorded_while_a_review_command_holds_the_project_does_not_deadlock() {
    let t = FreshDb::migrated().await;
    let alice = users::create(
        &t.db,
        &system("req-slo-alice"),
        &NewUser::human("alice", "alice", "alice@example.test"),
    )
    .await
    .expect("alice");
    let web = projects::create(
        &t.db,
        &system("req-slo-web"),
        &NewProject::new("web", alice.namespace_id, "Web", alice.user_id),
    )
    .await
    .expect("web");
    let a = open(&t, web.project_id, alice.user_id, "a", 'a').await;
    let b = open(&t, web.project_id, alice.user_id, "b", 'b').await;
    let seq = request_scan(&t.db, a.id, RequestId::parse("req-slo-q").expect("id"))
        .await
        .expect("request")
        .expect("open");
    assert_eq!(
        begin_scan(&t.db, a.id, seq).await.expect("begin"),
        ScanStart::Scan
    );
    let result = ScanResult {
        status: ScanStatus::Scanned,
        reason: None,
        head: Some(oid('a')),
        target_branch: a.target_branch.clone(),
        target_sha: Some(oid('9')),
        peers: 1,
        pairs_tried: 1,
        pairs_skipped: 0,
        pairs: vec![PairResult {
            other: b.id,
            other_iid: b.iid,
            other_head: oid('b'),
            outcome: PairOutcome::Conflict,
            reason: None,
            conflicts: vec!["README.md".to_owned()],
            conflicts_truncated: false,
        }],
    };
    let project = web.project_id.get();
    // The review command's first lock (the project row), held open.
    let mut held = t
        .hold_audited(
            ("project", project),
            &[format!(
                "SELECT 1 FROM forge.projects WHERE id = {project} FOR UPDATE"
            )],
        )
        .await;
    let db = t.db.clone();
    let mr = a.id;
    let recorded =
        tokio::spawn(async move { record_scan(&db, &system("req-slo-s"), mr, seq, &result).await });
    t.until_waiting("forge.").await;
    // The command's next locks: the merge requests (`review.lock`), then
    // the scan row (`request_scan_on`, a reopen or retarget).
    for id in [a.id, b.id] {
        let locked = tokio::time::timeout(
            Duration::from_secs(10),
            held.fetch_text(&format!(
                "SELECT id::text FROM forge.merge_requests WHERE id = {} FOR UPDATE",
                id.get()
            )),
        )
        .await
        .expect("the command's merge request lock is granted");
        assert_eq!(locked, id.get().to_string());
    }
    let scan = tokio::time::timeout(
        Duration::from_secs(10),
        held.fetch_text(&format!(
            "SELECT scan_seq::text FROM forge.merge_request_conflict_scans \
             WHERE merge_request_id = {} FOR UPDATE",
            a.id.get()
        )),
    )
    .await
    .expect("the command's scan row lock is granted");
    assert_eq!(scan, seq.to_string());
    held.commit().await;
    let recorded = tokio::time::timeout(Duration::from_secs(30), recorded)
        .await
        .expect("the record finishes")
        .expect("joined");
    assert_eq!(
        recorded.expect("recorded after the command commits"),
        ScanRecorded::Stored {
            predicted: vec![b.id],
            skipped: 0,
            status: ScanStatus::Scanned,
            reason: None,
        }
    );
    t.drop_now().await;
}

/// The project gone while the record waited for it (a purge): nothing
/// written, `Superseded` — not a foreign-key error.
#[tokio::test]
async fn a_scan_of_a_merge_request_without_a_project_is_superseded() {
    let t = FreshDb::migrated().await;
    let result = ScanResult {
        status: ScanStatus::Scanned,
        reason: None,
        head: Some(oid('a')),
        target_branch: RefName::parse("refs/heads/main").expect("ref"),
        target_sha: Some(oid('9')),
        peers: 0,
        pairs_tried: 0,
        pairs_skipped: 0,
        pairs: Vec::new(),
    };
    let recorded = record_scan(
        &t.db,
        &system("req-slo-gone"),
        MergeRequestId::new(i64::MAX),
        1,
        &result,
    )
    .await;
    assert_eq!(recorded.expect("recorded"), ScanRecorded::Superseded);
    t.drop_now().await;
}
