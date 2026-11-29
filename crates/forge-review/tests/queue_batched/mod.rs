//! Plan 18 S10 (ADR-0037 (d) 5): the landing section without a process per
//! member. Under the merge lock a batch reads every source tip with one
//! `for-each-ref`, uses the approval git facts its build read (checked
//! again by sha), decides every member in ONE transaction and records
//! every merge in ONE transaction. What it writes is what landing the
//! members one by one wrote: per merge request, in train order, the
//! `merge_request.merged` and `repository.pushed` audit rows and events of
//! the requester. A member refused under the lock leaves nothing written
//! (the decisions are one transaction); the batch is rebuilt without it.

use std::collections::BTreeMap;

use super::*;

impl World {
    /// A second web session of dave (a credential that can be revoked
    /// apart from the one the other entries use).
    async fn second_session(&self) -> i64 {
        forge_db::sessions::issue(
            &self.t.db,
            &system("req-session-2"),
            &forge_db::sessions::NewSession {
                user: self.dev,
                idle: Duration::from_secs(3600),
                absolute: Duration::from_secs(8 * 3600),
                oidc: None,
            },
        )
        .await
        .expect("session")
        .session_id
    }

    /// dave puts `mr` in the queue with web session `session`.
    async fn enqueue_with(&self, mr: &StoredMergeRequest, session_id: i64) {
        let who = session(self.dev);
        let proof = self
            .mr_proof(&who, Action::MergeQueueEnqueue, mr)
            .await
            .expect("allowed");
        self.review
            .enqueue(
                &request(&format!("req-enqueue-{}", mr.iid)),
                CredentialRef::Session(session_id),
                &proof,
                ready(self.repo),
                &QueueAsk {
                    sha: oid(mr.head_sha.as_deref().expect("head")),
                    method: None,
                },
            )
            .await
            .expect("enqueue");
    }

    /// Move branch `name` one commit ahead without telling the review side
    /// (no refresh: the merge request's recorded head stays).
    fn move_source(&self, name: &str) {
        let tip = self.tip(name);
        let mut all = self.base_files.to_vec();
        all.push(("moved.txt", "moved\n"));
        let moved = commit(&self.path, &all, Some(&tip));
        plumb(
            &self.path,
            &["update-ref", &format!("refs/heads/{name}"), &moved],
            None,
        );
        self.browser.invalidate(self.repo);
    }

    async fn attempts(&self) -> i64 {
        count(
            &self.t,
            "SELECT count(*) AS n FROM forge.merge_request_merges",
        )
        .await
    }
}

/// The golden record of a per-member landing, from the attempts: for each
/// merge request in train order its `merge_request.merged` row then the
/// target's `repository.pushed` row (actor dave, the attempt's request id
/// and credential), and the two events deduplicated by the merge id.
#[tokio::test]
async fn a_batched_landing_writes_the_same_audit_rows_and_events_as_per_member() {
    let mut w = world().await;
    let mut mrs = Vec::new();
    for name in ["ga", "gb", "gc"] {
        mrs.push(w.mr(name, &[(&format!("{name}.txt"), "x\n")]).await);
    }
    for mr in &mrs {
        w.enqueue(mr).await.expect("enqueue");
    }
    let worker = w.worker("w1");
    let logs = Captured::default();
    let sizes = {
        let _guard = logs.install();
        w.drive(&worker, &BTreeSet::new()).await
    };
    assert_eq!(sizes, [3]);
    let mut expected_audit = Vec::new();
    let mut expected_events = Vec::new();
    let mut old = w.base.clone();
    let mut reqs = BTreeSet::new();
    for mr in &mrs {
        let entry = w.entry_of(mr).await;
        assert_eq!(entry.state, EntryState::Merged);
        let id = entry.merge_id.expect("merge");
        let attempt = merges::merge_attempt(&w.t.db, id)
            .await
            .expect("read")
            .expect("attempt");
        assert_eq!(attempt.state, MergeState::Applied);
        let new = attempt.new_sha.as_ref().expect("new").as_str().to_owned();
        assert_eq!(
            attempt.expected_old.as_ref().map(ObjectId::as_str),
            Some(old.as_str())
        );
        let req = attempt.request_id.as_str().to_owned();
        reqs.insert(req.clone()); // clone: the expected rows own it too
        expected_audit.push(serde_json::json!({
            "action": "merge_request.merged", "actor_kind": "user",
            "actor_user_id": w.dev.get(), "credential_id": w.session,
            "request_id": req, "merge_id": id, "target_sha": old, "merged_sha": new,
        }));
        expected_audit.push(serde_json::json!({
            "action": "repository.pushed", "actor_kind": "user",
            "actor_user_id": w.dev.get(), "credential_id": w.session,
            "request_id": req, "merge_id": null, "target_sha": null, "merged_sha": null,
        }));
        expected_events.push(serde_json::json!({
            "event_type": "merge_request.merged", "aggregate_id": mr.id.get(),
            "actor_user_id": w.dev.get(), "request_id": req,
            "dedup_key": format!("merge_request_merged:{id}"),
        }));
        expected_events.push(serde_json::json!({
            "event_type": "repository.pushed", "aggregate_id": w.repo.get(),
            "actor_user_id": w.dev.get(), "request_id": req,
            "dedup_key": format!("merge_pushed:{id}"),
        }));
        old = new;
    }
    assert_eq!(old, w.tip("main"), "the target is the last step");
    let reqs: Vec<String> = reqs.into_iter().map(|r| format!("'{r}'")).collect();
    let audit =
        w.t.json_rows(&format!(
            "SELECT action, actor_kind, actor_user_id, credential_id, request_id, \
             (details->>'merge_id')::bigint AS merge_id, details->>'target_sha' AS target_sha, \
             details->>'merged_sha' AS merged_sha FROM forge.audit_log \
             WHERE action IN ('merge_request.merged', 'repository.pushed') \
             AND request_id IN ({}) ORDER BY id",
            reqs.join(",")
        ))
        .await;
    assert_eq!(audit, expected_audit);
    let events =
        w.t.json_rows(
            "SELECT event_type, aggregate_id, actor_user_id, request_id, dedup_key \
             FROM forge.events WHERE dedup_key LIKE 'merge_request_merged:%' \
             OR dedup_key LIKE 'merge_pushed:%' ORDER BY id",
        )
        .await;
    assert_eq!(events, expected_events);
    // Plan 18 S10: under the lock, no process per member — the target's
    // tip, the one `for-each-ref`, the compare-and-swap and the train
    // ref's retirement; the records' commit lists and attribution come
    // from the build's walk of the train (S10 leftover; before: 3 more
    // per member).
    let landed = logs.named("forge.merge_queue.batch_landed");
    assert_eq!(landed.len(), 1, "{landed:?}");
    let spawns = landed[0]["git_spawns"].as_u64().expect("git_spawns");
    assert_eq!(spawns, 4, "git_spawns under the lock: {}", landed[0]);
}

#[tokio::test]
async fn a_source_moved_after_build_is_refused_under_the_lock() {
    let mut w = world().await;
    let first = w.mr("ma", &[("ma.txt", "x\n")]).await;
    let second = w.mr("mb", &[("mb.txt", "x\n")]).await;
    w.enqueue(&first).await.expect("enqueue");
    w.enqueue(&second).await.expect("enqueue");
    let worker = w.worker("w1");
    let built = worker.tick().await.expect("tick").expect("due");
    assert_eq!(built.outcome, "built");
    let queue = w.queue_id().await;
    // After the build (and its approval facts) the source moves in git
    // only: the merge request still records the tested head.
    w.move_source("ma");
    w.finish_pipeline(queue, &BTreeSet::new()).await;
    let landing = worker.tick().await.expect("tick").expect("due");
    assert_eq!(landing.outcome, "abandoned", "{landing:?}");
    assert_eq!(w.tip("main"), w.base, "nothing landed");
    assert_eq!(w.attempts().await, 0, "the refused decisions wrote nothing");
    let removed = w.entry_of(&first).await;
    assert_eq!(removed.state, EntryState::Removed);
    assert_eq!(removed.reason.as_deref(), Some("source_moved"));
    assert_eq!(
        removed.error_code.as_deref(),
        Some(ErrorCode::HeadChanged.id())
    );
    w.drive(&worker, &BTreeSet::new()).await;
    assert_eq!(
        w.state_of(&first).await,
        forge_core::MergeRequestState::Open
    );
    assert_eq!(
        w.state_of(&second).await,
        forge_core::MergeRequestState::Merged
    );
    assert!(!w.main_has("ma.txt"));
    assert!(w.main_has("mb.txt"));
}

#[tokio::test]
async fn one_refusal_in_a_batched_decision_rebuilds_without_it() {
    let mut w = world().await;
    let mut mrs = Vec::new();
    for name in ["ra", "rb", "rc"] {
        mrs.push(w.mr(name, &[(&format!("{name}.txt"), "x\n")]).await);
    }
    let other = w.second_session().await;
    w.enqueue(&mrs[0]).await.expect("enqueue");
    w.enqueue_with(&mrs[1], other).await;
    w.enqueue(&mrs[2]).await.expect("enqueue");
    let worker = w.worker("w1");
    let built = worker.tick().await.expect("tick").expect("due");
    assert_eq!(built.outcome, "built");
    let queue = w.queue_id().await;
    let refused_batch = built.batch_id.expect("batch");
    // The middle member's credential is revoked while the batch tests.
    let _revoked = forge_db::sessions::revoke(
        &w.t.db,
        &system("req-revoke"),
        other,
        forge_core::SessionRevokeReason::Logout,
    )
    .await
    .expect("revoke");
    w.finish_pipeline(queue, &BTreeSet::new()).await;
    let landing = worker.tick().await.expect("tick").expect("due");
    assert_eq!(landing.outcome, "abandoned", "{landing:?}");
    assert_eq!(landing.batch_id, Some(refused_batch));
    // One transaction: the first member's decision is not left behind.
    assert_eq!(w.attempts().await, 0, "nothing of the refused batch stays");
    assert_eq!(w.tip("main"), w.base);
    let removed = w.entry_of(&mrs[1]).await;
    assert_eq!(removed.state, EntryState::Removed);
    assert_eq!(removed.reason.as_deref(), Some("credential_revoked"));
    for mr in [&mrs[0], &mrs[2]] {
        assert_eq!(
            w.entry_of(mr).await.state,
            EntryState::Queued,
            "back in order"
        );
    }
    let sizes = w.drive(&worker, &BTreeSet::new()).await;
    assert_eq!(sizes, [2], "rebuilt without the refused member");
    for (mr, file, merged) in [
        (&mrs[0], "ra.txt", true),
        (&mrs[1], "rb.txt", false),
        (&mrs[2], "rc.txt", true),
    ] {
        assert_eq!(w.main_has(file), merged, "{file}");
        let want = if merged {
            forge_core::MergeRequestState::Merged
        } else {
            forge_core::MergeRequestState::Open
        };
        assert_eq!(w.state_of(mr).await, want);
    }
}

/// The captured `forge.git.spawn` events of `lines`, by subcommand.
fn spawns_by_subcommand(lines: &[serde_json::Value]) -> BTreeMap<String, u64> {
    let mut by = BTreeMap::new();
    for line in lines {
        if line["fields"]["message"] == "forge.git.spawn" {
            let sub = line["fields"]["subcommand"]
                .as_str()
                .unwrap_or("?")
                .to_owned();
            *by.entry(sub).or_insert(0) += 1;
        }
    }
    by
}

/// The index of the first captured line named `event`.
fn first_named(lines: &[serde_json::Value], event: &str) -> usize {
    lines
        .iter()
        .position(|l| l["fields"]["event"] == event)
        .unwrap_or_else(|| panic!("no {event}"))
}

/// What one tick that built and landed a document batch of `n` cost in
/// git processes: the build (`batch_built`'s field), everything after it
/// and the landing under the lock (`batch_landed`'s field), by subcommand.
struct Spent {
    build: BTreeMap<String, u64>,
    build_total: u64,
    after_build: u64,
    locked: u64,
}

impl World {
    /// `n` document merge requests, each adding its own file, checked on
    /// `main` and enqueued; `moved`: `main` moves one commit on after the
    /// checks (the stored trial merges are for the old tip, so the build
    /// merges each member on the new one itself).
    async fn doc_batch(&mut self, n: usize, moved: bool) -> Vec<StoredMergeRequest> {
        let mut mrs = Vec::with_capacity(n);
        for i in 0..n {
            let name = format!("s{i:02}");
            mrs.push(self.mr(&name, &[(&format!("{name}.txt"), "x\n")]).await);
        }
        for mr in &mrs {
            self.enqueue(mr).await.expect("enqueue");
        }
        if moved {
            let mut files = self.base_files.to_vec();
            files.push(("moved.md", "moved\n"));
            let next = commit(&self.path, &files, Some(self.base.as_str()));
            plumb(&self.path, &["update-ref", "refs/heads/main", &next], None);
            self.browser.invalidate(self.repo);
        }
        mrs
    }

    /// One tick of `worker` (it builds and lands the batch), its spawns.
    async fn land_counted(&self, worker: &MergeQueue, mrs: &[StoredMergeRequest]) -> Spent {
        let logs = Captured::default();
        let report = {
            let _guard = logs.install();
            worker.tick().await.expect("tick").expect("due")
        };
        assert_eq!(report.outcome, "landed", "{report:?}");
        for mr in mrs {
            assert_eq!(self.entry_of(mr).await.state, EntryState::Merged);
        }
        let lines = logs.lines();
        let built = first_named(&lines, "forge.merge_queue.batch_built");
        let landed = first_named(&lines, "forge.merge_queue.batch_landed");
        let build = spawns_by_subcommand(&lines[..built]);
        let build_total: u64 = build.values().sum();
        let field = |i: usize| {
            lines[i]["fields"]["git_spawns"]
                .as_u64()
                .expect("git_spawns")
        };
        assert_eq!(
            build_total,
            field(built),
            "the build's field counts each spawn"
        );
        let after_build: u64 = spawns_by_subcommand(&lines[built..landed]).values().sum();
        println!(
            "spawns n={} build={build_total} {build:?} after_build={after_build} \
             locked={} land_ms={}",
            mrs.len(),
            field(landed),
            lines[landed]["fields"]["land_ms"]
        );
        Spent {
            build,
            build_total,
            after_build,
            locked: field(landed),
        }
    }

    /// Every member's `repository.pushed` record lists the commits git
    /// lists for its step alone (`rev-list <new> ^<old>`: the call the
    /// landing made per member before the train's walk), in git's order,
    /// with git's total.
    async fn records_are_git_s(&self, mrs: &[StoredMergeRequest]) {
        let mut old = self.base.clone();
        for mr in mrs {
            let entry = self.entry_of(mr).await;
            let attempt = merges::merge_attempt(&self.t.db, entry.merge_id.expect("merge"))
                .await
                .expect("read")
                .expect("attempt");
            let new = attempt.new_sha.as_ref().expect("new").as_str().to_owned();
            assert_eq!(
                attempt.expected_old.as_ref().map(ObjectId::as_str),
                Some(old.as_str())
            );
            let listed = plumb(&self.path, &["rev-list", &new, &format!("^{old}")], None);
            let listed: Vec<&str> = listed.lines().collect();
            let rows = self
                .t
                .json_rows(&format!(
                    "SELECT details->'refs'->0->'commits' AS commits, \
                     (details->>'total_commits')::bigint AS total \
                     FROM forge.audit_log WHERE action = 'repository.pushed' \
                     AND details->'refs'->0->>'old' = '{old}' \
                     AND details->'refs'->0->>'new' = '{new}'"
                ))
                .await;
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["commits"], serde_json::json!(listed), "{}", mr.iid);
            assert_eq!(rows[0]["total"], serde_json::json!(listed.len()));
            old = new;
        }
    }
}

/// Plan 18 S10 leftover (ADR-0037 Amendment 2026-11-29 e), golden: a
/// document batch of `N` built and landed in one tick. The build starts
/// two git processes per member — its train step's `merge-tree` and
/// `commit-tree` — and a fixed number besides: the target's tip and the
/// train ref (`for-each-ref` 2), the `.forge-ci.yml` look-ups (`ls-tree`
/// 2), the isolation diffs and the approval paths (`diff-tree --stdin` 2),
/// CODEOWNERS once (`ls-tree` 1), one walk of the train (`rev-list` 1) and
/// the train ref's move (`update-ref` 1): 2N + 9 (before: 6N + 5). Under
/// the merge lock the landing starts 4 whatever N is — the target's tip,
/// the source tips, the compare-and-swap, the train ref's retirement
/// (before: 3N + 4: each record's commit list and its range). The records
/// are git's own.
#[tokio::test]
async fn a_doc_batch_costs_two_git_per_member_to_build_and_none_to_land() {
    const N: usize = 8;
    let mut w = world_with(DOC_BASE).await;
    let mrs = w.doc_batch(N, false).await;
    let spent = w.land_counted(&w.worker("w1"), &mrs).await;
    let n = N as u64;
    assert_eq!(spent.build.get("merge-tree"), Some(&n), "{:?}", spent.build);
    assert_eq!(
        spent.build.get("commit-tree"),
        Some(&n),
        "{:?}",
        spent.build
    );
    assert_eq!(spent.build.get("diff-tree"), Some(&2), "{:?}", spent.build);
    assert_eq!(spent.build.get("rev-list"), Some(&1), "{:?}", spent.build);
    assert_eq!(spent.build_total, 2 * n + 9, "{:?}", spent.build);
    assert_eq!(spent.locked, 4);
    assert_eq!(spent.after_build, 5, "the lint's look-up and the landing");
    w.records_are_git_s(&mrs).await;
    w.t.drop_now().await;
}

/// The target moved after the members' checks: their stored trial merges
/// and merge bases are for the old tip, so the build walks the heads above
/// its base once for their merge bases (`rev-list`), merges every member
/// on its base in one `merge-tree --stdin` and reads the base's tree once
/// (`cat-file`) — 2N + 12, not 3 more per member. The landing is the same.
#[tokio::test]
async fn a_doc_batch_on_a_moved_target_merges_its_members_on_the_base_in_one_git() {
    const N: usize = 8;
    let mut w = world_with(DOC_BASE).await;
    let mrs = w.doc_batch(N, true).await;
    let base = w.tip("main");
    w.base = base;
    let spent = w.land_counted(&w.worker("w1"), &mrs).await;
    let n = N as u64;
    assert_eq!(
        spent.build.get("merge-tree"),
        Some(&(n + 1)),
        "{:?}",
        spent.build
    );
    assert_eq!(spent.build.get("cat-file"), Some(&1), "{:?}", spent.build);
    assert_eq!(spent.build.get("merge-base"), None, "{:?}", spent.build);
    assert_eq!(spent.build.get("rev-list"), Some(&2), "{:?}", spent.build);
    assert_eq!(spent.build_total, 2 * n + 12, "{:?}", spent.build);
    assert_eq!(spent.locked, 4);
    w.records_are_git_s(&mrs).await;
    w.t.drop_now().await;
}
