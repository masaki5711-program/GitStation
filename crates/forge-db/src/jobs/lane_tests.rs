//! The reserved lane of a runner (merge load test 2026-11-28, §7: the
//! prepare jobs waited p50 98 s for a slot while each took 1.7 s): the
//! lane's runs claim only the reserved kinds, are not counted against the
//! per-kind caps of the general runs, share the ordering keys, and wait on
//! their own wake subscription (a notification for another kind never
//! leaves a general run asleep, and the lane's kind wakes the lane while
//! every general run is busy).

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

use forge_errors::ErrorCode;
use serde_json::json;
use tokio::sync::{watch, Notify};

use super::runner_tests::{has, Script, Scripted};
use super::tests::{kind, queued};
use super::*;
use crate::test_support::*;
use crate::wake::{Channel, WakeHub, Woken};

const T: Duration = Duration::from_secs(30);
const SAFETY: Duration = Duration::from_secs(10);
const WELL_BEFORE: Duration = Duration::from_secs(3);
const SOON: Duration = Duration::from_secs(30);

fn of_mr(k: &str, mr: i64) -> NewJob {
    NewJob {
        kind: kind(k),
        payload: json!({ "merge_request_id": mr }),
        max_attempts: MaxAttempts::DEFAULT,
        timeout: JobTimeout::new(T).expect("timeout"),
        dedup_key: None,
        origin_request_id: forge_core::RequestId::parse("req-lane").expect("id"),
        origin_event_seq: None,
    }
}

/// A handler that tells `ran` and, for the merge requests in `hold`, waits
/// until `gate` opens.
fn held(hold: &'static [i64], gate: &watch::Sender<bool>, ran: &Arc<Notify>) -> Script {
    let gate = gate.subscribe();
    let ran = Arc::clone(ran);
    Arc::new(move |job: ClaimedJob| {
        let mut gate = gate.clone(); // clone: each run waits on its own receiver
        let ran = Arc::clone(&ran);
        Box::pin(async move {
            ran.notify_one();
            let mr = job.payload["merge_request_id"].as_i64().unwrap_or(0);
            if hold.contains(&mr) {
                let _open = gate.wait_for(|open| *open).await;
            }
            Ok(())
        })
    })
}

/// A runner with `test.bulk` and `test.fast` (cap 1 each) and `test.fast`
/// reserved.
fn two_kinds(t: &FreshDb, bulk: Script, fast: Script) -> JobRunner {
    let mut r = JobRunner::new(t.db.clone(), WorkerId::generate()); // clone: pool handles
    for (k, run) in [("test.bulk", bulk), ("test.fast", fast)] {
        r.register(Arc::new(Scripted { kind: kind(k), run }))
            .expect("register");
        r.limit_kind(&kind(k), NonZeroUsize::MIN);
    }
    r.reserve(&[kind("test.fast")]).expect("reserve");
    r
}

async fn until(what: &str, ok: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ok() {
        assert!(Instant::now() < deadline, "never {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The general runs are full (each kind at its cap, older bulk work
/// ready): the lane still runs the reserved kind, beside the cap, and
/// never takes the other kind or a merge request that runs already.
#[tokio::test]
async fn a_reserved_lane_runs_its_kind_while_the_general_runs_are_full() {
    let t = FreshDb::migrated().await;
    let gate = watch::channel(false).0;
    let ran = Arc::new(Notify::new());
    let r = Arc::new(two_kinds(
        &t,
        held(&[1, 4], &gate, &ran),
        held(&[2], &gate, &ran),
    ));
    assert_eq!(r.reserved_kinds(), [kind("test.fast")]);
    let bulk1 = queued(&t, &of_mr("test.bulk", 1)).await;
    let fast2 = queued(&t, &of_mr("test.fast", 2)).await;
    let _bulk4 = queued(&t, &of_mr("test.bulk", 4)).await;
    let fast2_again = queued(&t, &of_mr("test.fast", 2)).await;
    let fast3 = queued(&t, &of_mr("test.fast", 3)).await;
    let general = |r: &Arc<JobRunner>| {
        let r = Arc::clone(r);
        tokio::spawn(async move { r.run_once().await })
    };
    let g1 = general(&r);
    until("bulk 1 running", || r.running() == 1).await;
    let g2 = general(&r);
    until("fast 2 running", || r.running() == 2).await;
    assert!(
        r.run_once().await.expect("run").is_none(),
        "both kinds at their cap for the general runs"
    );
    // The lane: merge request 2 is busy, so its second job waits; 3 runs.
    let lane = r.run_reserved_once().await.expect("lane");
    assert!(
        matches!(lane, Some(Ran::Succeeded(id)) if id == fast3),
        "{lane:?}"
    );
    assert!(
        r.run_reserved_once().await.expect("lane").is_none(),
        "only bulk work and a busy merge request are left: the lane takes neither"
    );
    gate.send_replace(true);
    let first = g1.await.expect("join").expect("run");
    assert!(
        matches!(first, Some(Ran::Succeeded(id)) if id == bulk1),
        "{first:?}"
    );
    let second = g2.await.expect("join").expect("run");
    assert!(
        matches!(second, Some(Ran::Succeeded(id)) if id == fast2),
        "{second:?}"
    );
    let lane = r.run_reserved_once().await.expect("lane");
    assert!(
        matches!(lane, Some(Ran::Succeeded(id)) if id == fast2_again),
        "{lane:?}"
    );
    assert_eq!(r.running(), 0);
    t.drop_now().await;
}

/// A runner without a lane: its reserved run claims nothing; a lane of a
/// kind without a handler is a bug, refused at setup.
#[tokio::test]
async fn a_lane_needs_a_registered_kind() {
    let t = FreshDb::migrated().await;
    let ran = Arc::new(Notify::new());
    let gate = watch::channel(true).0;
    let mut r = JobRunner::new(t.db.clone(), WorkerId::generate()); // clone: pool handles
    r.register(Arc::new(Scripted {
        kind: kind("test.fast"),
        run: held(&[], &gate, &ran),
    }))
    .expect("register");
    queued(&t, &of_mr("test.fast", 1)).await;
    assert!(r.reserved_kinds().is_empty());
    assert!(r.run_reserved_once().await.expect("lane").is_none());
    let err = r.reserve(&[kind("test.other")]).expect_err("no handler");
    assert_eq!(err.code(), ErrorCode::Internal);
    assert!(has(&err, "reason", "unregistered_reserved_kind"), "{err:?}");
    assert!(r.reserved_kinds().is_empty(), "nothing reserved");
    t.drop_now().await;
}

async fn hub_on(t: &mut FreshDb) -> WakeHub {
    let hub = WakeHub::spawn(&t.db, &Channel::ALL).expect("hub");
    let mut rx = hub.subscribe_unseen(Channel::Jobs);
    assert_eq!(rx.wait(SOON).await, Woken::Reconnected);
    t.db = t.db.clone().with_wake(hub.clone(), SAFETY); // clone: handles
    hub
}

/// One general slot and one lane slot of `forge worker`, both idle-waiting.
fn slots(r: &Arc<JobRunner>) -> [tokio::task::JoinHandle<()>; 2] {
    let general = {
        let r = Arc::clone(r);
        tokio::spawn(async move {
            loop {
                if r.run_once().await.expect("run").is_none() {
                    r.wait_for_work().await.expect("wait");
                }
            }
        })
    };
    let lane = {
        let r = Arc::clone(r);
        tokio::spawn(async move {
            loop {
                if r.run_reserved_once().await.expect("lane").is_none() {
                    r.wait_for_reserved_work().await.expect("wait");
                }
            }
        })
    };
    [general, lane]
}

async fn within(what: &str, ran: &Notify) -> Duration {
    let started = Instant::now();
    tokio::time::timeout(SAFETY + T, ran.notified())
        .await
        .unwrap_or_else(|_| panic!("{what}: never run"));
    started.elapsed()
}

/// The lane waits on its own subscription: a bulk job wakes the idle
/// general run (the idle lane run never swallows its notification), and a
/// reserved job is claimed at once while the general run is busy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lane_and_the_general_runs_are_woken_apart() {
    let mut t = FreshDb::migrated().await;
    let hub = hub_on(&mut t).await;
    let gate = watch::channel(false).0;
    let bulk_ran = Arc::new(Notify::new());
    let fast_ran = Arc::new(Notify::new());
    let r = Arc::new(two_kinds(
        &t,
        held(&[1], &gate, &bulk_ran),
        held(&[], &gate, &fast_ran),
    ));
    let workers = slots(&r);
    tokio::time::sleep(Duration::from_millis(500)).await;
    queued(&t, &of_mr("test.bulk", 1)).await;
    let took = within("the bulk job", &bulk_ran).await;
    assert!(took < WELL_BEFORE, "bulk claimed after {took:?}");
    // The general run is held by bulk 1; the lane takes the fast job.
    tokio::time::sleep(Duration::from_millis(300)).await;
    queued(&t, &of_mr("test.fast", 2)).await;
    let took = within("the fast job", &fast_ran).await;
    assert!(took < WELL_BEFORE, "fast claimed after {took:?}");
    gate.send_replace(true);
    for w in workers {
        w.abort();
    }
    hub.stop(SOON).await.expect("stop");
    t.drop_now().await;
}
