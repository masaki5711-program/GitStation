//! Lock order of the version job's writers against the review commands
//! (merge load test 2026-11-29, follow-up of the conflict scan's
//! deadlock): a review command (the auto-merge's enqueue, an edit, a
//! reopen) locks the project row `FOR UPDATE` first
//! (`review::commands::facts`), then the merge request `FOR UPDATE`. A
//! writer that locks the merge request (or takes its `FOR KEY SHARE`
//! through a foreign key) before it takes the project's `FOR KEY SHARE`
//! deadlocks with it (ADR-0030 Amendment 2026-11-28 / 2026-11-29).
//!
//! Each test holds the command's first lock in a fixture transaction,
//! starts the writer, waits until it waits on a lock, then takes the
//! command's next lock (the merge request): it must be granted, and the
//! writer must finish once the fixture commits.

#![allow(clippy::expect_used, clippy::unwrap_used)] // tests may fail loudly

use std::future::Future;
use std::time::Duration;

use forge_core::{ObjectId, RefName, RequestId};

use super::*;
use crate::change::{Actor, ChangeContext};
use crate::projects::{self, NewProject};
use crate::test_support::FreshDb;
use crate::users::{self, NewUser};

fn oid(c: char) -> ObjectId {
    ObjectId::parse(&c.to_string().repeat(40)).expect("oid")
}

fn system(request: &str) -> ChangeContext {
    ChangeContext::new(Actor::System, RequestId::parse(request).expect("id"))
}

struct World {
    t: FreshDb,
    project: forge_core::ProjectId,
    mr: StoredMergeRequest,
}

/// One project with one open merge request without a version (so no
/// mergeability or scan row yet: a request inserts it).
async fn world() -> World {
    let t = FreshDb::migrated().await;
    let alice = users::create(
        &t.db,
        &system("req-vlo-alice"),
        &NewUser::human("alice", "alice", "alice@example.test"),
    )
    .await
    .expect("alice");
    let web = projects::create(
        &t.db,
        &system("req-vlo-web"),
        &NewProject::new("web", alice.namespace_id, "Web", alice.user_id),
    )
    .await
    .expect("web");
    let new = NewMergeRequest {
        title: "Revise".to_owned(),
        description: "synthetic".to_owned(),
        source_branch: RefName::parse("refs/heads/a").expect("ref"),
        target_branch: RefName::parse("refs/heads/main").expect("ref"),
        draft: false,
    };
    let as_alice = ChangeContext::new(
        Actor::User(alice.user_id),
        RequestId::parse("req-vlo-open").expect("id"),
    );
    let (mr, ()) = open_mr_decided(
        &t.db,
        &as_alice,
        web.project_id,
        alice.user_id,
        &new,
        |_| Ok(()),
    )
    .await
    .expect("open");
    World {
        t,
        project: web.project_id,
        mr,
    }
}

/// Hold the project `FOR UPDATE`, run `writer`, take the merge request
/// `FOR UPDATE` while the writer waits, commit; the writer's result.
async fn against_a_review_command<T, F>(w: &World, writer: F) -> T
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let project = w.project.get();
    let mut held =
        w.t.hold_audited(
            ("project", project),
            &[format!(
                "SELECT 1 FROM forge.projects WHERE id = {project} FOR UPDATE"
            )],
        )
        .await;
    let running = tokio::spawn(writer);
    w.t.until_waiting("forge.").await;
    let locked = tokio::time::timeout(
        Duration::from_secs(10),
        held.fetch_text(&format!(
            "SELECT id::text FROM forge.merge_requests WHERE id = {} FOR UPDATE",
            w.mr.id.get()
        )),
    )
    .await
    .expect("the command's merge request lock is granted");
    assert_eq!(locked, w.mr.id.get().to_string());
    held.commit().await;
    tokio::time::timeout(Duration::from_secs(30), running)
        .await
        .expect("the writer finishes")
        .expect("joined")
}

/// `record_mr_version` (the version job): it locked the merge request
/// `FOR UPDATE`, then inserted the version (a foreign key to the project).
#[tokio::test]
async fn a_version_recorded_while_a_review_command_holds_the_project_does_not_deadlock() {
    let w = world().await;
    let (db, mr) = (w.t.db.clone(), w.mr.id);
    let recorded = against_a_review_command(&w, async move {
        record_mr_version(&db, &system("req-vlo-v"), mr, &oid('a'), None).await
    })
    .await;
    assert_eq!(
        recorded.expect("recorded after the command commits"),
        VersionOutcome::Added { version: 1 }
    );
    w.t.drop_now().await;
}

/// `request_check` (the version job, the first check of a merge request):
/// the row's insert takes the merge request's and then the project's
/// `FOR KEY SHARE` through its foreign keys.
#[tokio::test]
async fn a_first_mergeability_request_while_a_review_command_holds_the_project_does_not_deadlock() {
    let w = world().await;
    let (db, mr) = (w.t.db.clone(), w.mr.id);
    let requested = against_a_review_command(&w, async move {
        request_check(&db, mr, RequestId::parse("req-vlo-c").expect("id")).await
    })
    .await;
    assert_eq!(requested.expect("requested"), Some(1));
    w.t.drop_now().await;
}

/// `request_check_backstop` (the prepare job): as [`request_check`].
#[tokio::test]
async fn a_first_backstop_request_while_a_review_command_holds_the_project_does_not_deadlock() {
    let w = world().await;
    let (db, mr) = (w.t.db.clone(), w.mr.id);
    let requested = against_a_review_command(&w, async move {
        request_check_backstop(
            &db,
            mr,
            RequestId::parse("req-vlo-b").expect("id"),
            false,
            Duration::from_secs(60),
        )
        .await
    })
    .await;
    assert_eq!(requested.expect("requested").map(|b| b.check_seq), Some(1));
    w.t.drop_now().await;
}

/// `request_scan` (the version job, the first conflict scan): the scan
/// row's insert, as [`request_check`].
#[tokio::test]
async fn a_first_scan_request_while_a_review_command_holds_the_project_does_not_deadlock() {
    let w = world().await;
    let (db, mr) = (w.t.db.clone(), w.mr.id);
    let requested = against_a_review_command(&w, async move {
        request_scan(&db, mr, RequestId::parse("req-vlo-s").expect("id")).await
    })
    .await;
    assert_eq!(requested.expect("requested"), Some(1));
    w.t.drop_now().await;
}

/// `request_scan_for_head` (the version job after a version): as
/// [`request_scan`].
#[tokio::test]
async fn a_first_scan_request_for_a_head_while_a_review_command_holds_the_project_does_not_deadlock(
) {
    let w = world().await;
    let (db, mr) = (w.t.db.clone(), w.mr.id);
    let requested = against_a_review_command(&w, async move {
        request_scan_for_head(
            &db,
            mr,
            &oid('a'),
            RequestId::parse("req-vlo-h").expect("id"),
        )
        .await
    })
    .await;
    assert_eq!(requested.expect("requested"), ScanAsk::Requested(1));
    w.t.drop_now().await;
}

/// `auto_merge::record_state` (the auto-merge's first verdict of a merge
/// request): the state row's insert, as [`request_check`].
#[tokio::test]
async fn a_first_auto_merge_state_while_a_review_command_holds_the_project_does_not_deadlock() {
    let w = world().await;
    let (db, mr, project) = (w.t.db.clone(), w.mr.id, w.project);
    let recorded = against_a_review_command(&w, async move {
        let head = oid('a');
        let request_id = RequestId::parse("req-vlo-am").expect("id");
        auto_merge::record_state(
            &db,
            &auto_merge::NewState {
                merge_request: mr,
                project,
                head_sha: &head,
                state: "waiting",
                class: None,
                reason: "risk_pending",
                detail: None,
                error_code: None,
                request_id: &request_id,
            },
        )
        .await
    })
    .await;
    assert!(recorded.expect("recorded"), "a first state is a change");
    w.t.drop_now().await;
}

/// `checks::doc_revisions::record_merge_request_documents` (the documents
/// a merge request revises): the rows' insert, as [`request_check`].
#[tokio::test]
async fn first_documents_recorded_while_a_review_command_holds_the_project_do_not_deadlock() {
    let w = world().await;
    let (db, mr, project) = (w.t.db.clone(), w.mr.id, w.project);
    let recorded = against_a_review_command(&w, async move {
        crate::checks::doc_revisions::record_merge_request_documents(
            &db,
            project,
            mr,
            &"a".repeat(40),
            &[forge_core::doc_revision::DocKey::original("QP-07-001")],
        )
        .await
    })
    .await;
    recorded.expect("recorded after the command commits");
    w.t.drop_now().await;
}
