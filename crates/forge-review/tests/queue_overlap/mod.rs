//! Plan 18 S9 overlap (ADR-0037 Amendment 2026-11-29 b): with
//! `merge_queue.speculation_depth` > 1 a document queue (no `.forge-ci.yml`:
//! its front lands in the step that polls it) builds the next train on the
//! front's train WHILE the front lands, instead of after it. The next batch
//! is one deeper while the front is live and the front once it landed; a
//! front that does not land drops it (`predecessor_failed`), its entries
//! back in order; every merge request lands once, in queue order, each on
//! the one before it. Depth 1 keeps building after the landing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use super::*;

/// What the landing hook saw behind the front while it landed.
type Seen = Arc<Mutex<Option<qdb::StoredBatch>>>;

impl World {
    /// A document worker: batches of at most `doc`, `depth` live batches.
    fn overlapping(&self, name: &str, depth: usize, doc: usize) -> MergeQueue {
        MergeQueue::new(self.merger.clone(), name, self.rules()).with_limits(QueueLimits {
            poll: Duration::ZERO,
            idle: Duration::ZERO,
            doc_batch_max: doc,
            speculation_depth: depth,
            ..QueueLimits::default()
        })
    }

    /// `n` merge requests `o<i>` adding their own file, all enqueued; the
    /// files, in queue order.
    async fn overlap_queued(&mut self, n: usize) -> (Vec<StoredMergeRequest>, Vec<String>) {
        let mut mrs = Vec::with_capacity(n);
        let mut files = Vec::with_capacity(n);
        for i in 0..n {
            let name = format!("o{i:02}");
            let file = format!("{name}.txt");
            let mr = self.mr(&name, &[(&file, "x\n")]).await;
            mrs.push(mr);
            files.push(file);
        }
        for mr in &mrs {
            self.enqueue(mr).await.expect("enqueue");
        }
        (mrs, files)
    }

    /// Tick until no queue is due (no pipeline is written: document
    /// batches decide in process).
    async fn settle(&self, worker: &MergeQueue) {
        for _ in 0..40 {
            if worker.tick().await.expect("tick").is_none() {
                return;
            }
        }
        panic!("the queue never settled");
    }

    /// Every batch of the queue, oldest first.
    async fn all_batches(&self) -> Vec<qdb::StoredBatch> {
        let rows = self
            .t
            .json_rows("SELECT id AS n FROM forge.merge_queue_batches ORDER BY id")
            .await;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let id = r["n"].as_i64().expect("id");
            out.push(
                qdb::batch(&self.t.db, id)
                    .await
                    .expect("read")
                    .expect("batch"),
            );
        }
        out
    }

    /// `main`'s first-parent chain after `from`: one commit per merge
    /// request, in queue order, the k-th holding exactly the first k files
    /// (each landed on the one before it, none lost, none twice).
    fn assert_in_order(&self, from: &str, files: &[String]) {
        let chain = plumb(
            &self.path,
            &[
                "rev-list",
                "--first-parent",
                "--reverse",
                &format!("{from}..refs/heads/main"),
            ],
            None,
        );
        let commits: Vec<&str> = chain.lines().collect();
        assert_eq!(commits.len(), files.len(), "one commit per merge request");
        for (k, commit) in commits.iter().enumerate() {
            let tree = plumb(&self.path, &["ls-tree", "--name-only", commit], None);
            let names: BTreeSet<&str> = tree.lines().collect();
            for (i, file) in files.iter().enumerate() {
                assert_eq!(
                    names.contains(file.as_str()),
                    i <= k,
                    "commit {k} and {file}: {names:?}"
                );
            }
        }
    }
}

/// A landing hook that, at the first landing only, waits (bounded) for a
/// batch built behind the landing front and keeps it; then runs `then`.
fn watch_behind(
    db: forge_db::Db,
    queue: i64,
    seen: Seen,
    bound: Duration,
    then: Arc<dyn Fn() + Send + Sync>,
) -> forge_review::AfterFence {
    let first = Arc::new(AtomicBool::new(true));
    Arc::new(move || {
        let (db, seen, first, then) = (db.clone(), seen.clone(), first.clone(), then.clone());
        Box::pin(async move {
            if !first.swap(false, Ordering::SeqCst) {
                return;
            }
            let until = std::time::Instant::now() + bound;
            while std::time::Instant::now() < until {
                let live = qdb::live_batches(&db, queue).await.expect("live");
                if let Some(behind) = live.get(1) {
                    *seen.lock().expect("seen") = Some(behind.clone());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            then();
        })
    })
}

#[tokio::test]
async fn a_doc_queue_builds_the_next_train_while_the_front_lands() {
    let mut w = world_with(DOC_BASE).await;
    let (mrs, files) = w.overlap_queued(4).await;
    let queue = w.queue_id().await;
    let seen: Seen = Arc::new(Mutex::new(None));
    let hook = watch_behind(
        w.t.db.clone(),
        queue,
        seen.clone(),
        Duration::from_secs(20),
        Arc::new(|| {}),
    );
    let worker = w.overlapping("w1", 2, 2).with_after_fence(hook);
    w.settle(&worker).await;
    let batches = w.all_batches().await;
    assert_eq!(batches.len(), 2, "two trains of two: {batches:?}");
    let (front, next) = (&batches[0], &batches[1]);
    // Built while the front was landing: one deeper, on its train.
    let behind = seen
        .lock()
        .expect("seen")
        .clone()
        .expect("a batch was built behind the landing front");
    assert_eq!(behind.id, next.id);
    assert_eq!(
        (behind.depth, behind.parent_batch_id, behind.state),
        (2, Some(front.id), BatchState::Testing)
    );
    assert_eq!(behind.base_sha, front.train_sha);
    // Both landed, in order, each on the one before.
    assert_eq!(front.state, BatchState::Landed);
    assert_eq!((next.state, next.depth), (BatchState::Landed, 1));
    for mr in &mrs {
        assert_eq!(w.entry_of(mr).await.state, EntryState::Merged);
    }
    w.assert_in_order(&w.base, &files);
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_front_that_does_not_land_drops_the_train_built_behind_it() {
    let mut w = world_with(DOC_BASE).await;
    let (mrs, files) = w.overlap_queued(4).await;
    let queue = w.queue_id().await;
    let seen: Seen = Arc::new(Mutex::new(None));
    // Once the next train is built, someone pushes to main under the
    // landing front: its compare-and-swap fails (`target_moved`).
    let moved = commit(
        &w.path,
        &[w.base_files, &[("other.txt", "o\n")]].concat(),
        Some(&w.base),
    );
    let (path, to) = (w.path.clone(), moved.clone());
    let push = Arc::new(move || {
        plumb(&path, &["update-ref", "refs/heads/main", &to], None);
    });
    let hook = watch_behind(
        w.t.db.clone(),
        queue,
        seen.clone(),
        Duration::from_secs(20),
        push,
    );
    let worker = w.overlapping("w1", 2, 2).with_after_fence(hook);
    w.settle(&worker).await;
    let batches = w.all_batches().await;
    let behind = seen
        .lock()
        .expect("seen")
        .clone()
        .expect("a batch was built behind the landing front");
    let front = &batches[0];
    assert_eq!(behind.parent_batch_id, Some(front.id));
    assert_eq!(
        (front.state, front.reason.as_deref()),
        (BatchState::Abandoned, Some("target_moved"))
    );
    let dropped = batches
        .iter()
        .find(|b| b.id == behind.id)
        .expect("the batch behind");
    assert_eq!(
        (dropped.state, dropped.reason.as_deref()),
        (BatchState::Abandoned, Some("predecessor_failed"))
    );
    // Nothing landed on the old base; rebuilt on the push, every merge
    // request once, in queue order.
    for b in batches.iter().filter(|b| b.state == BatchState::Landed) {
        assert_ne!(b.base_sha.as_str(), w.base, "landed on the moved target");
    }
    for mr in &mrs {
        assert_eq!(w.entry_of(mr).await.state, EntryState::Merged);
    }
    assert!(w.main_has("other.txt"));
    w.assert_in_order(&moved, &files);
    w.t.drop_now().await;
}

#[tokio::test]
async fn depth_1_builds_the_next_train_after_the_landing() {
    let mut w = world_with(DOC_BASE).await;
    let (_mrs, files) = w.overlap_queued(4).await;
    let queue = w.queue_id().await;
    let seen: Seen = Arc::new(Mutex::new(None));
    // Depth 1 never builds behind: the hook waits its whole bound once.
    let hook = watch_behind(
        w.t.db.clone(),
        queue,
        seen.clone(),
        Duration::from_secs(2),
        Arc::new(|| {}),
    );
    let worker = w.overlapping("w1", 1, 2).with_after_fence(hook);
    w.settle(&worker).await;
    assert!(seen.lock().expect("seen").is_none(), "nothing built behind");
    let batches = w.all_batches().await;
    assert_eq!(batches.len(), 2);
    assert!(batches
        .iter()
        .all(|b| b.depth == 1 && b.parent_batch_id.is_none()));
    w.assert_in_order(&w.base, &files);
    w.t.drop_now().await;
}
