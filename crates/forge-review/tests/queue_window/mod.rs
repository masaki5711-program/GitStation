//! ADR-0037 Amendment 2026-11-29 f: the train accumulation window of a
//! document queue (`merge_queue.doc_train_window_ms`). Right after the
//! worker built or landed a batch of the queue, a document batch is not
//! built while fewer entries are queued than its bound: the step is
//! `gathering`, nothing is written, and the queue is due again when the
//! window ends. A whole batch queued builds at once; a first batch builds at
//! once; a window of zero is the behavior before it. Every entry still
//! lands once, in queue order.

use super::*;

/// Long enough that the steps between a landing and the next tick (the
/// mergeability checks again on the moved target, the enqueues) stay
/// inside it on a loaded machine.
const WINDOW: Duration = Duration::from_secs(8);

impl World {
    /// A document worker with batches of at most `doc`, `depth` live
    /// batches and the accumulation window `window`.
    fn gathering_worker(&self, depth: usize, doc: usize, window: Duration) -> MergeQueue {
        MergeQueue::new(self.merger.clone(), "w1", self.rules()).with_limits(QueueLimits {
            poll: Duration::ZERO,
            idle: Duration::ZERO,
            doc_batch_max: doc,
            speculation_depth: depth,
            doc_train_window: window,
            ..QueueLimits::default()
        })
    }

    /// `n` merge requests `g<i>` adding their own file (not enqueued: the
    /// git work is done before a window is open).
    async fn gather_mrs(&mut self, n: usize) -> Vec<StoredMergeRequest> {
        let mut mrs = Vec::with_capacity(n);
        for i in 0..n {
            let name = format!("g{i:02}");
            mrs.push(self.mr(&name, &[(&format!("{name}.txt"), "x\n")]).await);
        }
        mrs
    }

    /// Every batch's size, oldest first.
    async fn gathered_sizes(&self) -> Vec<i64> {
        self.t
            .json_rows("SELECT size AS n FROM forge.merge_queue_batches ORDER BY id")
            .await
            .iter()
            .map(|r| r["n"].as_i64().expect("size"))
            .collect()
    }

    /// The target moved: `mrs` checked again on it (as the prepare job
    /// would) and enqueued.
    async fn recheck_and_enqueue(&self, mrs: &[StoredMergeRequest]) {
        for mr in mrs {
            self.checked(mr.id).await;
            self.enqueue(mr).await.expect("enqueue");
        }
    }

    /// Tick until no queue is due; the outcomes, in order.
    async fn tick_until_quiet(&self, worker: &MergeQueue) -> Vec<&'static str> {
        let mut outcomes = Vec::new();
        for _ in 0..40 {
            match worker.tick().await.expect("tick") {
                Some(report) => outcomes.push(report.outcome),
                None => return outcomes,
            }
        }
        panic!("the queue never settled: {outcomes:?}");
    }
}

#[tokio::test]
async fn a_doc_batch_right_after_a_landing_gathers_until_the_window_ends() {
    let mut w = world_with(DOC_BASE).await;
    let mrs = w.gather_mrs(3).await;
    let worker = w.gathering_worker(1, 32, WINDOW);
    // The first batch: nothing landed yet, no window — built and landed.
    w.enqueue(&mrs[0]).await.expect("enqueue");
    let first = worker.tick().await.expect("tick").expect("due");
    assert_eq!(first.outcome, "landed");
    let opened = std::time::Instant::now();
    w.recheck_and_enqueue(&mrs[1..]).await;
    // Two of 32 queued inside the window: no batch, nothing removed.
    let held = worker.tick().await.expect("tick").expect("due");
    assert_eq!(held.outcome, "gathering");
    assert_eq!(held.batch_id, None);
    assert!(opened.elapsed() < WINDOW, "the test ran past its window");
    assert_eq!(w.gathered_sizes().await, [1]);
    for mr in &mrs[1..] {
        assert_eq!(w.entry_of(mr).await.state, EntryState::Queued);
    }
    // Released due at the window's end, not at once.
    let due = qdb::next_due(&w.t.db).await.expect("due").expect("a queue");
    assert!(!due.is_zero() && due <= WINDOW, "{due:?}");
    assert!(
        worker.tick().await.expect("tick").is_none(),
        "not due inside the window"
    );
    tokio::time::sleep(WINDOW.saturating_sub(opened.elapsed()) + Duration::from_millis(300)).await;
    // The window ended: one batch of both, landed in the tick that built it.
    let landed = worker.tick().await.expect("tick").expect("due");
    assert_eq!(landed.outcome, "landed");
    assert_eq!(w.gathered_sizes().await, [1, 2]);
    for mr in &mrs {
        assert_eq!(w.entry_of(mr).await.state, EntryState::Merged);
    }
    let chain = plumb(
        &w.path,
        &["rev-list", "--first-parent", "refs/heads/main"],
        None,
    );
    assert_eq!(chain.lines().count(), 4, "the base and three merges");
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_whole_batch_queued_builds_inside_the_window() {
    let mut w = world_with(DOC_BASE).await;
    let mrs = w.gather_mrs(3).await;
    let worker = w.gathering_worker(1, 2, WINDOW);
    w.enqueue(&mrs[0]).await.expect("enqueue");
    assert_eq!(
        worker.tick().await.expect("tick").expect("due").outcome,
        "landed"
    );
    w.recheck_and_enqueue(&mrs[1..]).await;
    // Two queued and the bound is two: no reason to wait.
    let next = worker.tick().await.expect("tick").expect("due");
    assert_eq!(next.outcome, "landed");
    assert_eq!(w.gathered_sizes().await, [1, 2]);
    for mr in &mrs {
        assert_eq!(w.entry_of(mr).await.state, EntryState::Merged);
    }
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_window_of_zero_builds_at_once_after_a_landing() {
    let mut w = world_with(DOC_BASE).await;
    let mrs = w.gather_mrs(2).await;
    let worker = w.gathering_worker(1, 32, Duration::ZERO);
    w.enqueue(&mrs[0]).await.expect("enqueue");
    assert_eq!(
        worker.tick().await.expect("tick").expect("due").outcome,
        "landed"
    );
    w.recheck_and_enqueue(&mrs[1..]).await;
    let next = worker.tick().await.expect("tick").expect("due");
    assert_eq!(next.outcome, "landed", "as before the window");
    assert_eq!(w.gathered_sizes().await, [1, 1]);
    w.t.drop_now().await;
}

/// At depth 2 the build behind a landing front gathers too: a whole batch
/// queued is built on the front's train at once, the short rest waits for
/// the window — on the target, after the front landed.
#[tokio::test]
async fn the_build_behind_a_landing_front_gathers_too() {
    let mut w = world_with(DOC_BASE).await;
    let base = w.tip("main");
    let mrs = w.gather_mrs(5).await;
    for mr in &mrs {
        w.enqueue(mr).await.expect("enqueue");
    }
    let worker = w.gathering_worker(2, 2, WINDOW);
    let started = std::time::Instant::now();
    let outcomes = w.tick_until_quiet(&worker).await;
    assert_eq!(outcomes.last(), Some(&"gathering"), "{outcomes:?}");
    // [g0 g1] on the target, [g2 g3] on its train while it landed; g4
    // alone is short of the bound and waits.
    assert_eq!(w.gathered_sizes().await, [2, 2]);
    for mr in &mrs[..4] {
        assert_eq!(w.entry_of(mr).await.state, EntryState::Merged);
    }
    assert_eq!(w.entry_of(&mrs[4]).await.state, EntryState::Queued);
    assert!(started.elapsed() < WINDOW, "the test ran past its window");
    // The window started again at the last landing, before the quiet.
    tokio::time::sleep(WINDOW + Duration::from_millis(300)).await;
    w.tick_until_quiet(&worker).await;
    assert_eq!(w.gathered_sizes().await, [2, 2, 1]);
    for mr in &mrs {
        assert_eq!(w.entry_of(mr).await.state, EntryState::Merged);
    }
    // Each merge landed on the one before it, in queue order.
    let chain = plumb(
        &w.path,
        &[
            "rev-list",
            "--first-parent",
            "--reverse",
            &format!("{base}..refs/heads/main"),
        ],
        None,
    );
    let commits: Vec<&str> = chain.lines().collect();
    assert_eq!(commits.len(), 5, "one commit per merge request");
    for (k, commit) in commits.iter().enumerate() {
        let tree = plumb(&w.path, &["ls-tree", "--name-only", commit], None);
        for i in 0..5 {
            assert_eq!(
                tree.lines().any(|n| n == format!("g{i:02}.txt")),
                i <= k,
                "commit {k}: {tree}"
            );
        }
    }
    w.t.drop_now().await;
}

/// A queue with a CI definition never opens a window: after a landing the
/// next (short) batch is built at once and waits for its pipeline.
#[tokio::test]
async fn a_ci_queue_never_gathers() {
    let mut w = world().await;
    let mrs = w.gather_mrs(2).await;
    let worker = w.gathering_worker(1, 32, WINDOW);
    w.enqueue(&mrs[0]).await.expect("enqueue");
    assert_eq!(w.drive(&worker, &BTreeSet::new()).await, [1]);
    assert_eq!(w.entry_of(&mrs[0]).await.state, EntryState::Merged);
    w.recheck_and_enqueue(&mrs[1..]).await;
    let next = worker.tick().await.expect("tick").expect("due");
    assert_eq!(next.outcome, "built", "a pipeline to wait for, no window");
    assert_eq!(w.gathered_sizes().await, [1, 1]);
    w.t.drop_now().await;
}
