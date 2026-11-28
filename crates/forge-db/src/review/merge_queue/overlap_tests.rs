//! Plan 18 S9 overlap (ADR-0037 Amendment 2026-11-29 b): with
//! `merge_queue.speculation_depth` > 1 the worker builds the next train on
//! a document front's train while the front lands. The build usually ends
//! after the landing, so `create_batch` accepts a parent that is no longer
//! live only when it `landed` on the new batch's base — the new batch is
//! then the front (depth 1, its parent kept). A parent that failed or was
//! abandoned, a base that is not the landed train, or depth 1 (ADR-0030's
//! queue) refuses it, and the entries stay `queued` in their order.

use std::time::Duration;

use forge_core::{MergeMethod, ObjectId, RequestId};

use super::lock_order_tests::{oid, world, World};
use super::*;
use crate::change::{Actor, ChangeContext};
use crate::review::merges::{enqueue_mr_decided, CredentialRef, NewEntry};
use crate::review::{open_mr_decided, NewMergeRequest, StoredMergeRequest};

/// A second merge request (`b` into `main`) by alice.
async fn second_mr(w: &World) -> StoredMergeRequest {
    let new = NewMergeRequest {
        title: "Revise b".to_owned(),
        description: "synthetic".to_owned(),
        source_branch: forge_core::RefName::parse("refs/heads/b").expect("ref"),
        target_branch: forge_core::RefName::parse("refs/heads/main").expect("ref"),
        draft: false,
    };
    let ctx = ChangeContext::new(
        Actor::User(w.alice),
        RequestId::parse("req-ov-open-b").expect("id"),
    );
    let (mr, ()) = open_mr_decided(&w.t.db, &ctx, w.web.project_id, w.alice, &new, |_| Ok(()))
        .await
        .expect("open b");
    mr
}

async fn enqueue(w: &World, mr: &StoredMergeRequest, head: char) -> StoredEntry {
    let ctx = ChangeContext::new(
        Actor::User(w.alice),
        RequestId::parse(&format!("req-ov-enqueue-{}", mr.iid)).expect("id"),
    );
    let new = NewEntry {
        head_sha: oid(head),
        method: MergeMethod::Squash,
        message: None,
        credential: CredentialRef::Session(1),
    };
    let (entry, ()) = enqueue_mr_decided(
        &w.t.db,
        &ctx,
        (w.web.project_id, mr.iid),
        w.alice,
        &new,
        |_| Ok(()),
        |_| "synthetic".to_owned(),
    )
    .await
    .expect("enqueue");
    db_entry(w, entry.id).await
}

async fn db_entry(w: &World, id: i64) -> StoredEntry {
    let found = entries(&w.t.db, queue_of(w).await, &[EntryState::Queued])
        .await
        .expect("entries")
        .into_iter()
        .find(|e| e.id == id);
    found.expect("a queued entry")
}

async fn queue_of(w: &World) -> i64 {
    let rows =
        w.t.json_rows("SELECT id AS n FROM forge.merge_queues ORDER BY id LIMIT 1")
            .await;
    rows[0]["n"].as_i64().expect("queue")
}

fn new_batch(
    queue: i64,
    w: &World,
    entry: i64,
    base: ObjectId,
    train: ObjectId,
    parent: Option<i64>,
    max_depth: usize,
) -> NewBatch {
    NewBatch {
        queue,
        project: w.web.project_id,
        base,
        train: train.clone(), // clone: the member's step is the train
        members: vec![BatchMember {
            entry,
            train_sha: train,
            isolate: None,
        }],
        request_id: RequestId::parse("req-ov-batch").expect("id"),
        deadline: Duration::from_secs(600),
        pipeline: None,
        parent,
        max_depth,
    }
}

/// The front `n` (entry `a`, base `b`, train `c`) and the queued entry of
/// the second merge request, whose train `d` is built on `c`.
async fn front_and_next(w: &World) -> (i64, i64, i64) {
    let first = enqueue(w, &w.mr, 'a').await;
    let other = second_mr(w).await;
    let second = enqueue(w, &other, 'e').await;
    let queue = first.queue_id;
    let front = create_batch(
        &w.t.db,
        &new_batch(queue, w, first.id, oid('b'), oid('c'), None, 2),
    )
    .await
    .expect("front")
    .expect("built");
    (queue, front, second.id)
}

#[tokio::test]
async fn a_train_built_on_a_front_that_landed_meanwhile_is_the_new_front() {
    let w = world().await;
    let (queue, front, next) = front_and_next(&w).await;
    assert!(begin_landing(&w.t.db, front).await.expect("landing"));
    assert_eq!(
        batch_landed_chain(&w.t.db, front).await.expect("landed"),
        Some(0)
    );
    // Built on the landed train `c`: the front, its parent kept.
    let built = create_batch(
        &w.t.db,
        &new_batch(queue, &w, next, oid('c'), oid('d'), Some(front), 2),
    )
    .await
    .expect("create")
    .expect("accepted");
    let stored = batch(&w.t.db, built).await.expect("read").expect("batch");
    assert_eq!(
        (stored.depth, stored.parent_batch_id, stored.state),
        (1, Some(front), BatchState::Testing)
    );
    assert_eq!(stored.base_sha, oid('c'));
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_train_built_on_a_front_that_landed_on_another_base_is_refused() {
    let w = world().await;
    let (queue, front, next) = front_and_next(&w).await;
    assert!(begin_landing(&w.t.db, front).await.expect("landing"));
    batch_landed_chain(&w.t.db, front).await.expect("landed");
    // Not the landed train (`c`): refused. Depth 1 (ADR-0030): refused too.
    for (base, depth) in [(oid('f'), 2), (oid('c'), 1)] {
        let refused = create_batch(
            &w.t.db,
            &new_batch(queue, &w, next, base, oid('d'), Some(front), depth),
        )
        .await
        .expect("create");
        assert_eq!(refused, None, "depth {depth}");
    }
    assert!(live_batches(&w.t.db, queue).await.expect("live").is_empty());
    db_entry(&w, next).await; // still queued
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_train_built_on_a_front_that_failed_meanwhile_is_refused() {
    let w = world().await;
    let (queue, front, next) = front_and_next(&w).await;
    let end = BatchEnd {
        from: BatchState::Testing,
        state: BatchState::Failed,
        reason: "train_lint_failed",
        error_code: None,
        removed: Vec::new(),
        reaped: false,
        batch_limit: None,
    };
    assert!(end_batch(&w.t.db, front, &end).await.expect("ended"));
    let refused = create_batch(
        &w.t.db,
        &new_batch(queue, &w, next, oid('c'), oid('d'), Some(front), 2),
    )
    .await
    .expect("create");
    assert_eq!(refused, None);
    // Both entries are queued, in their order (the front's first).
    let queued = entries(&w.t.db, queue, &[EntryState::Queued])
        .await
        .expect("entries");
    let ids: Vec<i64> = queued.iter().map(|e| e.id).collect();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids.last(), Some(&next));
    w.t.drop_now().await;
}

/// Review MEDIUM: a queue paused while the front landed refuses the train
/// built behind it (it stays queued; the next build after the pause is on
/// the target).
#[tokio::test]
async fn a_train_built_on_a_landed_front_of_a_paused_queue_is_refused() {
    let w = world().await;
    let (queue, front, next) = front_and_next(&w).await;
    assert!(begin_landing(&w.t.db, front).await.expect("landing"));
    batch_landed_chain(&w.t.db, front).await.expect("landed");
    w.t.exec_superuser(&format!(
        "UPDATE forge.merge_queues SET paused = true WHERE id = {queue}"
    ))
    .await;
    let refused = create_batch(
        &w.t.db,
        &new_batch(queue, &w, next, oid('c'), oid('d'), Some(front), 2),
    )
    .await
    .expect("create");
    assert_eq!(refused, None);
    assert!(live_batches(&w.t.db, queue).await.expect("live").is_empty());
    db_entry(&w, next).await; // still queued
    w.t.drop_now().await;
}
