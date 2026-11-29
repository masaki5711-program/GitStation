#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly (rust/testing.md)
//! The merge queue (M4 C8, ADR-0030) against a real bare repository and the
//! development database: "merge when ready" (`Review::enqueue`), the worker
//! (`MergeQueue::tick`) building trains, the bisection of a red batch, the
//! landing (one compare-and-swap to the tested commit, the normal merge
//! record), a target moved by someone else, the pause, the entries that
//! run alone (a migration, a `forge/risk` stop), two workers and a worker
//! that died mid-landing. The train's pipeline is the test's: it writes the
//! `merge_queue` pipeline row the runner would have finished. The merge
//! result of auto-merge entries is judged by forge-checks' real
//! `forge/risk` rules (M4 close), as `forge serve` wires them.

mod common;
// Load test 2026-11-19 (ADR-0037 addendum): the enqueue's early refusal.
mod queue_fast;
mod queue_paths;
mod queue_train_lint;
// Plan 18 S3 (ADR-0037 (a)): the queue's and auto-merge's wakes.
mod queue_wake;
// Plan 18 S7 (ADR-0037 (b)): the document fast path.
mod queue_doc_fast;
// Plan 18 S9 (ADR-0037 (d) 4): speculative trains.
mod queue_speculation;
// Plan 18 S9 overlap (ADR-0037 Amendment 2026-11-29 b): a document front's
// landing and the next train's build at once.
mod queue_overlap;
// Plan 18 S10 (ADR-0037 (d) 5): the landing without a process per member.
mod queue_batched;
// ADR-0037 Amendment 2026-11-29 f: a document queue's train accumulation
// window.
mod queue_window;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use forge_auth::{prove, Action, MergeRequestCtx, Principal, ProjectCtx, RefProtection};
use forge_core::merge_queue::{BatchState, EntryState, Isolation};
use forge_core::{
    CheckConclusion, CheckName, CheckStatus, MergeRequestId, MergeState, ObjectId, ProjectId,
    RequestId, Role, UserId,
};
use forge_db::repositories;
use forge_db::review::merge_queue as qdb;
use forge_db::review::{merges, request_check, MergeabilityRequest, RefreshRequest};
use forge_db::test_support::FreshDb;
use forge_errors::ErrorCode;
use forge_git::browse::{BrowseLimits, Browser};
use forge_git::{Git, GitConfig, StorageRoot};
use forge_review::approvals::ReviewGit;
use forge_review::{
    check, refresh, CredentialRef, MergeQueue, Mergeability, Merger, NewFields, QueueAsk,
    QueueLimits, Review, StoredMergeRequest, StoredQueueEntry, VersionRefs,
};

fn plumb(repo: &Path, args: &[&str], input: Option<&[u8]>) -> String {
    use std::io::Write as _;
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "forge-test")
        .env("GIT_AUTHOR_EMAIL", "forge-test@example.invalid")
        .env("GIT_COMMITTER_NAME", "forge-test")
        .env("GIT_COMMITTER_EMAIL", "forge-test@example.invalid")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("git");
    let mut stdin = child.stdin.take().expect("stdin");
    if let Some(input) = input {
        stdin.write_all(input).expect("write");
    }
    drop(stdin);
    let out = child.wait_with_output().expect("wait");
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

/// A commit whose tree holds `files` (paths may have one directory level)
/// on top of `parent`.
fn commit(repo: &Path, files: &[(&str, &str)], parent: Option<&str>) -> String {
    let mut top: Vec<String> = Vec::new();
    let mut dirs: std::collections::BTreeMap<String, Vec<(String, String)>> =
        std::collections::BTreeMap::new();
    for (name, content) in files {
        let blob = plumb(
            repo,
            &["hash-object", "-w", "--stdin"],
            Some(content.as_bytes()),
        );
        match name.rsplit_once('/') {
            Some((dir, file)) => dirs
                .entry(dir.to_owned())
                .or_default()
                .push((file.to_owned(), blob)),
            None => top.push(format!("100644 blob {blob}\t{name}")),
        }
    }
    for (dir, entries) in dirs {
        // One level per call (enough for these tests: db/migrations is
        // built as db -> migrations).
        let mut listing = String::new();
        let mut sorted = entries;
        sorted.sort();
        for (file, blob) in sorted {
            listing.push_str(&format!("100644 blob {blob}\t{file}\n"));
        }
        let mut tree = plumb(repo, &["mktree"], Some(listing.as_bytes()));
        let parts: Vec<&str> = dir.split('/').collect();
        for part in parts.iter().skip(1).rev() {
            let wrapped = format!("040000 tree {tree}\t{part}\n");
            tree = plumb(repo, &["mktree"], Some(wrapped.as_bytes()));
        }
        top.push(format!("040000 tree {tree}\t{}", parts[0]));
    }
    top.sort_by(|a, b| a.split('\t').nth(1).cmp(&b.split('\t').nth(1)));
    let listing: String = top.iter().map(|l| format!("{l}\n")).collect();
    let tree = plumb(repo, &["mktree"], Some(listing.as_bytes()));
    let mut args = vec!["commit-tree", tree.as_str(), "-m", "synthetic"];
    if let Some(p) = parent {
        args.extend(["-p", p]);
    }
    plumb(repo, &args, None)
}

fn oid(raw: &str) -> ObjectId {
    ObjectId::parse(raw).expect("oid")
}

struct World {
    t: FreshDb,
    _home: tempfile::TempDir,
    _root: tempfile::TempDir,
    path: PathBuf,
    git: Git,
    storage: StorageRoot,
    browser: Browser,
    review: Review,
    merger: Merger,
    owner: UserId,
    dev: UserId,
    project: ProjectId,
    repo: forge_core::RepoId,
    base: String,
    /// The files every commit of the test starts from (`BASE`, or
    /// `DOC_BASE` without a CI definition).
    base_files: &'static [(&'static str, &'static str)],
    session: i64,
}

/// `main`'s files: with a `.forge-ci.yml`, so a train gets its pipeline
/// job (the tests write the `merge_queue` pipeline row themselves).
const BASE: &[(&str, &str)] = &[
    ("README.md", "base\n"),
    (
        ".forge-ci.yml",
        "# synthetic: the test writes the train pipeline\n",
    ),
];
/// `main`'s files in a repository without a CI definition (documents).
const DOC_BASE: &[(&str, &str)] = &[("README.md", "base\n")];

/// `acme/web` with `main` at a base commit; olga owns it, dave is a
/// Developer.
async fn world() -> World {
    world_with(BASE).await
}

/// [`world`] with `main` at `base_files`.
async fn world_with(base_files: &'static [(&'static str, &'static str)]) -> World {
    let t = FreshDb::migrated().await;
    let owner = user(&t, "olga").await;
    let dev = user(&t, "dave").await;
    let web = project(&t, owner, &[(dev, Role::Developer)]).await;
    let _marked = repositories::mark_ready(&t.db, &system("req-ready"), web.repository_id)
        .await
        .expect("ready");
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let git = Git::new(GitConfig::new("git", home.path()));
    let storage = StorageRoot::open(root.path()).expect("root");
    let path = storage
        .init_bare(&git, web.repository_id, uuid::Uuid::new_v4(), None)
        .await
        .expect("init");
    let base = commit(&path, base_files, None);
    plumb(&path, &["update-ref", "refs/heads/main", &base], None);
    let browser = Browser::new(git.clone(), storage.clone(), BrowseLimits::default());
    let review = Review::new(t.db.clone(), Arc::new(browser.clone()))
        .with_review_git(ReviewGit::new(git.clone(), storage.clone()));
    let merger =
        Merger::new(t.db.clone(), git.clone(), storage.clone()).with_browser(browser.clone());
    let session = forge_db::sessions::issue(
        &t.db,
        &system("req-session"),
        &forge_db::sessions::NewSession {
            user: dev,
            idle: Duration::from_secs(3600),
            absolute: Duration::from_secs(8 * 3600),
            oidc: None,
        },
    )
    .await
    .expect("session")
    .session_id;
    World {
        t,
        _home: home,
        _root: root,
        path,
        git,
        storage,
        browser,
        review,
        merger,
        owner,
        dev,
        project: web.project_id,
        repo: web.repository_id,
        base,
        base_files,
        session,
    }
}

impl World {
    /// The queue's worker; `poll` zero so a waiting queue is due at once.
    fn worker(&self, name: &str) -> MergeQueue {
        MergeQueue::new(self.merger.clone(), name, self.rules()).with_limits(QueueLimits {
            poll: Duration::ZERO,
            idle: Duration::ZERO,
            ..QueueLimits::default()
        })
    }

    /// forge-checks' `forge/risk` rules, as `forge serve` gives the queue.
    fn rules(&self) -> Arc<forge_checks::risk::Risk> {
        Arc::new(forge_checks::risk::Risk::new(
            self.t.db.clone(),
            self.git.clone(),
            self.storage.clone(),
            self.browser.clone(),
            Arc::new(self.t.db.clone()),
        ))
    }

    fn tip(&self, branch: &str) -> String {
        plumb(
            &self.path,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
            None,
        )
    }

    /// Whether `file` is in `main`'s tree.
    fn main_has(&self, file: &str) -> bool {
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(&self.path)
            .args(["cat-file", "-e", &format!("refs/heads/main:{file}")])
            .output()
            .expect("cat-file");
        out.status.success()
    }

    /// Branch `name` one commit ahead of the base with `files`, and its
    /// merge request (checked as the worker does), by dave.
    async fn mr(&mut self, name: &str, files: &[(&str, &str)]) -> StoredMergeRequest {
        let mut all = self.base_files.to_vec();
        all.extend_from_slice(files);
        let head = commit(&self.path, &all, Some(&self.base));
        self.mr_at(name, &head).await
    }

    /// Branch `name` at commit `head` and its merge request (checked as
    /// the worker does), by dave.
    async fn mr_at(&mut self, name: &str, head: &str) -> StoredMergeRequest {
        plumb(
            &self.path,
            &["update-ref", &format!("refs/heads/{name}"), head],
            None,
        );
        self.browser.invalidate(self.repo);
        let proof = open_proof(
            &self.t,
            &session(self.dev),
            self.project,
            (name, "main"),
            false,
        )
        .await
        .expect("open proof");
        let mr = self
            .review
            .open(
                &request(&format!("req-open-{name}")),
                &proof,
                ready(self.repo),
                &NewFields {
                    title: format!("Change {name}"),
                    description: String::new(),
                },
            )
            .await
            .expect("open");
        self.checked(mr.id).await;
        self.review
            .merge_request(self.project, mr.iid)
            .await
            .expect("read")
            .expect("mr")
    }

    async fn checked(&self, mr: MergeRequestId) {
        let refs = VersionRefs::new(self.git.clone(), self.storage.clone());
        refresh(
            &self.t.db,
            &refs,
            RefreshRequest {
                merge_request: mr,
                pushed_by: None,
            },
            &RequestId::parse("req-refresh").expect("id"),
        )
        .await
        .expect("version");
        let seq = request_check(&self.t.db, mr, RequestId::parse("req-q").expect("id"))
            .await
            .expect("request")
            .expect("open");
        let checker = Mergeability::new(self.git.clone(), self.storage.clone());
        check(
            &self.t.db,
            &checker,
            MergeabilityRequest {
                merge_request: mr,
                check_seq: seq,
            },
            &RequestId::parse("req-check").expect("id"),
        )
        .await
        .expect("check");
        // This world has no worker: the steps above are the prepare job's
        // work, so its queued row is answered as the worker would answer
        // it (auto-merge does not ask for doc-lint while one is pending).
        self.t
            .exec_superuser(&format!(
                "UPDATE forge.jobs SET state = 'succeeded', finished_at = now() \
                 WHERE kind = 'merge_request.prepare' AND state = 'queued' \
                 AND payload->>'merge_request_id' = '{}'",
                mr.get()
            ))
            .await;
        self.browser.invalidate(self.repo);
    }

    /// The route's proof of `action` on `mr` for `who`.
    async fn mr_proof(
        &self,
        who: &Principal,
        action: Action,
        mr: &StoredMergeRequest,
    ) -> Result<forge_auth::Authorized<MergeRequestCtx>, forge_errors::ForgeError> {
        let project = loaded(&self.t, who, self.project).await;
        let rules = forge_db::protected_refs::rules_for(&self.t.db, self.project)
            .await
            .expect("rules");
        let protection = RefProtection::effective(rules.levels(&mr.target_branch));
        prove(
            who,
            action,
            MergeRequestCtx::merging(project, forge_review::loaded_merge_request(mr), protection),
        )
    }

    /// dave puts `mr` in the queue.
    async fn enqueue(
        &self,
        mr: &StoredMergeRequest,
    ) -> Result<StoredQueueEntry, forge_errors::ForgeError> {
        let who = session(self.dev);
        let proof = self.mr_proof(&who, Action::MergeQueueEnqueue, mr).await?;
        self.review
            .enqueue(
                &request(&format!("req-enqueue-{}", mr.iid)),
                CredentialRef::Session(self.session),
                &proof,
                ready(self.repo),
                &QueueAsk {
                    sha: oid(mr.head_sha.as_deref().expect("head")),
                    method: None,
                },
            )
            .await
    }

    async fn queue_id(&self) -> i64 {
        let view = self
            .review
            .merge_queue(self.project, &branch("main"), 50)
            .await
            .expect("view");
        view.queue.expect("a queue").id
    }

    /// Write the train pipeline of the live batch (as the runner would
    /// finish it): red when the batch holds one of `bad`.
    async fn finish_pipeline(&self, queue: i64, bad: &BTreeSet<i64>) -> Option<(i64, bool)> {
        let batch = qdb::live_batch(&self.t.db, queue).await.expect("batch")?;
        if batch.state != BatchState::Testing {
            return None;
        }
        let found = self
            .t
            .json_rows(&format!(
                "SELECT count(*) AS n FROM forge.ci_pipelines WHERE sha = '{}' \
                 AND source = 'merge_queue'",
                batch.train_sha.as_str()
            ))
            .await;
        if found[0]["n"].as_i64() != Some(0) {
            return None;
        }
        let entries = qdb::batch_entries(&self.t.db, batch.id)
            .await
            .expect("entries");
        let red = entries.iter().any(|e| bad.contains(&e.iid));
        self.pipeline(&batch.train_sha, if red { "failed" } else { "succeeded" })
            .await;
        Some((batch.id, red))
    }

    async fn pipeline(&self, sha: &ObjectId, status: &str) {
        self.t
            .exec_superuser(&format!(
                "INSERT INTO forge.ci_pipelines (project_id, ref, sha, source, copy_mark, \
                 status, request_id) VALUES ({}, 'refs/heads/main', '{}', 'merge_queue', \
                 'open', '{status}', 'req-test-pipeline')",
                self.project.get(),
                sha.as_str()
            ))
            .await;
    }

    /// Tick until no queue is due; the pipelines finish as `bad` says.
    /// Returns the size of every batch built, in order.
    async fn drive(&self, worker: &MergeQueue, bad: &BTreeSet<i64>) -> Vec<usize> {
        let queue = self.queue_id().await;
        let mut sizes = Vec::new();
        let mut seen = BTreeSet::new();
        for _ in 0..80 {
            let report = worker.tick().await.expect("tick");
            if let Some(r) = &report {
                // A batch is counted the first time a tick names it: the
                // tick that built it (plan 18 S7: a document batch may
                // also land in that tick, so its outcome is not `built`).
                if let Some(id) = r.batch_id.filter(|id| seen.insert(*id)) {
                    let b = qdb::batch(&self.t.db, id)
                        .await
                        .expect("read")
                        .expect("batch");
                    sizes.push(b.size);
                }
            }
            self.finish_pipeline(queue, bad).await;
            if report.is_none() {
                return sizes;
            }
        }
        panic!("the queue never settled: {sizes:?}");
    }

    async fn entry_of(&self, mr: &StoredMergeRequest) -> StoredQueueEntry {
        self.review
            .merge_queue_entry(mr.id)
            .await
            .expect("read")
            .expect("an entry")
            .0
    }

    async fn state_of(&self, mr: &StoredMergeRequest) -> forge_core::MergeRequestState {
        self.review
            .merge_request(self.project, mr.iid)
            .await
            .expect("read")
            .expect("mr")
            .state
    }
}

async fn project_proof(
    w: &World,
    who: &Principal,
    action: Action,
) -> forge_auth::Authorized<ProjectCtx> {
    let project = loaded(&w.t, who, w.project).await;
    prove(who, action, ProjectCtx::new(project)).expect("allowed")
}

async fn four(w: &mut World) -> Vec<StoredMergeRequest> {
    let mut mrs = Vec::new();
    for name in ["fa", "fb", "fc", "fd"] {
        let mr = w.mr(name, &[(&format!("{name}.txt"), "x\n")]).await;
        mrs.push(mr);
    }
    for mr in &mrs {
        w.enqueue(mr).await.expect("enqueue");
    }
    mrs
}

/// Every merge request of `mrs` is merged exactly when it is not in `bad`;
/// the bad ones were removed with FG-CI-0023.
async fn assert_outcome(w: &World, mrs: &[StoredMergeRequest], bad: &BTreeSet<i64>) {
    for mr in mrs {
        let entry = w.entry_of(mr).await;
        let file = format!(
            "{}.txt",
            mr.source_branch.branch().expect("a branch").to_owned()
        );
        if bad.contains(&mr.iid) {
            assert_eq!(entry.state, EntryState::Removed, "!{}", mr.iid);
            assert_eq!(entry.reason.as_deref(), Some("checks_failed"));
            assert_eq!(
                entry.error_code.as_deref(),
                Some(ErrorCode::MergeQueueChecksFailed.id())
            );
            assert_eq!(w.state_of(mr).await, forge_core::MergeRequestState::Open);
            assert!(!w.main_has(&file), "{file} must not land");
        } else {
            assert_eq!(entry.state, EntryState::Merged, "!{}", mr.iid);
            assert_eq!(w.state_of(mr).await, forge_core::MergeRequestState::Merged);
            let attempt = merges::merge_attempt(&w.t.db, entry.merge_id.expect("merge"))
                .await
                .expect("read")
                .expect("attempt");
            assert_eq!(attempt.state, MergeState::Applied);
            assert!(w.main_has(&file), "{file} must land");
        }
    }
}

#[tokio::test]
async fn a_green_batch_of_four_lands_with_one_compare_and_swap() {
    let mut w = world().await;
    let mrs = four(&mut w).await;
    let worker = w.worker("w1");
    let sizes = w.drive(&worker, &BTreeSet::new()).await;
    assert_eq!(sizes, [4]);
    assert_outcome(&w, &mrs, &BTreeSet::new()).await;
    // The target is the tested train: its first parent chain is the four
    // merge commits on the base.
    let chain = plumb(
        &w.path,
        &["rev-list", "--first-parent", "refs/heads/main"],
        None,
    );
    assert_eq!(chain.lines().count(), 5, "{chain}");
    let batch_train = w
        .t
        .json_rows("SELECT train_sha AS t FROM forge.merge_queue_batches WHERE state = 'landed'")
        .await;
    assert_eq!(batch_train[0]["t"].as_str(), Some(w.tip("main").as_str()));
    // The normal merge record: one merged event per merge request.
    let merged = count(
        &w.t,
        "SELECT count(*) AS n FROM forge.events WHERE event_type = 'merge_request.merged'",
    )
    .await;
    assert_eq!(merged, 4);
    // Review MEDIUM (git): the train ref is deleted once the batch landed.
    let refs = plumb(&w.path, &["for-each-ref", "refs/merge-queue/"], None);
    assert!(refs.is_empty(), "{refs}");
    // Like a direct merge without delete_source_branch: the sources stay.
    for name in ["fa", "fb", "fc", "fd"] {
        assert!(!w.tip(name).is_empty(), "{name} kept");
    }
}

/// The train pipeline jobs (`ci.pipeline_create`, `source = merge_queue`).
async fn train_jobs(w: &World) -> i64 {
    count(
        &w.t,
        "SELECT count(*) AS n FROM forge.jobs WHERE kind = 'ci.pipeline_create' \
         AND payload ->> 'source' = 'merge_queue'",
    )
    .await
}

/// Merge load test 2026-11-17 (doc fast path, ADR-0030 §5): a train whose
/// commit has no `.forge-ci.yml` gets no pipeline job — the job would find
/// no definition and write nothing — so the verdict is "no pipeline" at
/// once and (plan 18 S7) the batch lands in the tick that built it, with
/// no pipeline row at all.
#[tokio::test]
async fn a_train_without_a_ci_definition_lands_without_a_pipeline_job() {
    let mut w = world_with(DOC_BASE).await;
    let mrs = four(&mut w).await;
    let worker = w.worker("w1");
    let landed = worker.tick().await.expect("tick").expect("due");
    assert_eq!(landed.outcome, "landed");
    assert_eq!(train_jobs(&w).await, 0, "no pipeline job for the train");
    assert_outcome(&w, &mrs, &BTreeSet::new()).await;
    let pipelines = count(&w.t, "SELECT count(*) AS n FROM forge.ci_pipelines").await;
    assert_eq!(pipelines, 0);
}

/// The other side of the fast path: with a `.forge-ci.yml` at the train
/// the job is enqueued with the batch and the batch waits for it.
#[tokio::test]
async fn a_train_with_a_ci_definition_waits_for_its_pipeline_job() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.enqueue(&a).await.expect("enqueue");
    let worker = w.worker("w1");
    let built = worker.tick().await.expect("tick").expect("due");
    assert_eq!(built.outcome, "built");
    assert_eq!(train_jobs(&w).await, 1);
    let next = worker.tick().await.expect("tick").expect("due");
    assert_eq!(next.outcome, "waiting");
    assert_eq!(w.tip("main"), w.base);
}

/// Review of f44e7afd: a train whose `.forge-ci.yml` cannot be read (git
/// does not answer `ls-tree` within the read timeout) falls back to the
/// pipeline job — never to "no pipeline" — and the batch waits for it.
#[tokio::test]
async fn a_train_whose_definition_cannot_be_read_still_gets_its_pipeline_job() {
    let mut w = world_with(DOC_BASE).await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.enqueue(&a).await.expect("enqueue");
    let fake = tempfile::tempdir().expect("fake git dir");
    let stalled = forge_git::test_git::stalled_git(w._home.path(), fake.path(), Some("ls-tree"));
    let merger = Merger::new(w.t.db.clone(), stalled, w.storage.clone())
        .with_browser(w.browser.clone())
        .with_timeouts(forge_review::MergeTimeouts {
            read: Duration::from_secs(2),
            ..forge_review::MergeTimeouts::default()
        })
        .expect("timeouts");
    let worker = MergeQueue::new(merger, "w1", w.rules()).with_limits(QueueLimits {
        poll: Duration::ZERO,
        idle: Duration::ZERO,
        ..QueueLimits::default()
    });
    let built = worker.tick().await.expect("tick").expect("due");
    assert_eq!(built.outcome, "built");
    assert_eq!(train_jobs(&w).await, 1, "the job decides, as before");
    let next = worker.tick().await.expect("tick").expect("due");
    assert_eq!(next.outcome, "waiting");
    assert_eq!(w.tip("main"), w.base);
}

/// Review of f44e7afd (ADR-0030 §5): the fast path never passes a required
/// check. With `ci/pipeline` required on `main` and no `.forge-ci.yml`, the
/// train gets no job and no pipeline, and the landing refuses the entry
/// with `required_check_missing` — what it did after the job ran.
#[tokio::test]
async fn a_required_pipeline_without_a_ci_definition_is_missing_at_the_landing() {
    let mut w = world_with(DOC_BASE).await;
    w.t.commit_audited(
        ("project", w.project.get()),
        &[
            format!(
                "INSERT INTO forge.protected_refs (project_id, pattern, push_min_role) \
                 VALUES ({}, 'refs/heads/main', 'developer')",
                w.project.get()
            ),
            format!(
                "INSERT INTO forge.protected_ref_merge_rules (protected_ref_id, project_id, \
                 required_approvals, required_checks, require_resolved_discussions) \
                 SELECT id, project_id, 0, ARRAY['ci/pipeline']::text[], false \
                 FROM forge.protected_refs WHERE project_id = {}",
                w.project.get()
            ),
        ],
    )
    .await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.enqueue(&a)
        .await
        .expect("ci/pipeline is the queue's to test");
    let worker = w.worker("w1");
    // Plan 18 S7: no pipeline to wait for — the landing decides in the
    // tick that built the batch.
    let built = worker.tick().await.expect("tick").expect("due");
    assert_eq!(built.outcome, "abandoned");
    assert_eq!(train_jobs(&w).await, 0);
    for _ in 0..5 {
        if worker.tick().await.expect("tick").is_none() {
            break;
        }
    }
    let entry = w.entry_of(&a).await;
    assert_eq!(entry.state, EntryState::Removed);
    assert_eq!(entry.reason.as_deref(), Some("required_check_missing"));
    assert_eq!(
        entry.error_code.as_deref(),
        Some(ErrorCode::MergeBlocked.id())
    );
    assert_eq!(w.tip("main"), w.base, "the target never moved");
    assert!(!w.main_has("fa.txt"));
}

#[tokio::test]
async fn a_testing_train_is_pinned_by_its_hidden_ref() {
    let mut w = world().await;
    let a = w
        .mr(
            "fa",
            &[(
                "fa.txt", "x
",
            )],
        )
        .await;
    w.enqueue(&a).await.expect("enqueue");
    let built = w.worker("w1").tick().await.expect("tick").expect("built");
    let batch = qdb::batch(&w.t.db, built.batch_id.expect("id"))
        .await
        .expect("read")
        .expect("batch");
    let queue = w.queue_id().await;
    let at = plumb(
        &w.path,
        &["rev-parse", &format!("refs/merge-queue/{queue}/train")],
        None,
    );
    assert_eq!(at, batch.train_sha.as_str());
}

#[tokio::test]
async fn one_bad_entry_of_four_is_found_by_bisection() {
    let mut w = world().await;
    let mrs = four(&mut w).await;
    let bad: BTreeSet<i64> = [mrs[2].iid].into();
    let sizes = w.drive(&w.worker("w1"), &bad).await;
    // 4 red → 2 green (lands) → 2 red → 1 red (removed) → 1 green.
    assert_eq!(sizes, [4, 2, 2, 1, 1]);
    assert_outcome(&w, &mrs, &bad).await;
}

#[tokio::test]
async fn two_bad_entries_are_both_found() {
    let mut w = world().await;
    let mrs = four(&mut w).await;
    let bad: BTreeSet<i64> = [mrs[1].iid, mrs[3].iid].into();
    w.drive(&w.worker("w1"), &bad).await;
    assert_outcome(&w, &mrs, &bad).await;
}

#[tokio::test]
async fn all_bad_entries_are_removed_and_the_target_never_moves() {
    let mut w = world().await;
    let mrs = four(&mut w).await;
    let bad: BTreeSet<i64> = mrs.iter().map(|m| m.iid).collect();
    w.drive(&w.worker("w1"), &bad).await;
    assert_outcome(&w, &mrs, &bad).await;
    assert_eq!(w.tip("main"), w.base);
}

#[tokio::test]
async fn a_target_moved_while_testing_rebuilds_the_train() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.enqueue(&a).await.expect("enqueue");
    let worker = w.worker("w1");
    let built = worker.tick().await.expect("tick").expect("a queue");
    assert_eq!(built.outcome, "built");
    // Someone pushes to main while the train is tested.
    let moved = commit(
        &w.path,
        &[w.base_files, &[("other.txt", "o\n")]].concat(),
        Some(&w.base),
    );
    plumb(&w.path, &["update-ref", "refs/heads/main", &moved], None);
    let queue = w.queue_id().await;
    w.finish_pipeline(queue, &BTreeSet::new()).await;
    let next = worker.tick().await.expect("tick").expect("due");
    assert_eq!(next.outcome, "abandoned");
    let old = qdb::batch(&w.t.db, built.batch_id.expect("id"))
        .await
        .expect("read")
        .expect("batch");
    assert_eq!(old.state, BatchState::Abandoned);
    assert_eq!(old.reason.as_deref(), Some("target_moved"));
    // Rebuilt on the new tip, tested again, landed on top of the push.
    let sizes = w.drive(&worker, &BTreeSet::new()).await;
    assert_eq!(sizes, [1]);
    assert!(w.main_has("fa.txt") && w.main_has("other.txt"));
    assert_eq!(w.entry_of(&a).await.state, EntryState::Merged);
}

#[tokio::test]
async fn a_paused_queue_builds_and_lands_nothing_until_resumed() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.enqueue(&a).await.expect("enqueue");
    let worker = w.worker("w1");
    worker.tick().await.expect("tick").expect("built");
    let queue = w.queue_id().await;
    w.finish_pipeline(queue, &BTreeSet::new()).await;
    // dave (Developer) stops the queue: the green batch does not land.
    let pause = project_proof(&w, &session(w.dev), Action::MergeQueuePause).await;
    let (outcome, stored) = w
        .review
        .set_queue_paused(&request("req-pause"), &pause, &branch("main"), true)
        .await
        .expect("pause");
    assert_eq!(outcome, forge_review::PauseOutcome::Changed);
    assert!(stored.paused);
    let paused = worker.tick().await.expect("tick").expect("due");
    assert_eq!(paused.outcome, "paused");
    assert_eq!(w.tip("main"), w.base);
    // A Developer may not resume (Maintainer); the owner does.
    let denied = prove(
        &session(w.dev),
        Action::MergeQueueManage,
        ProjectCtx::new(loaded(&w.t, &session(w.dev), w.project).await),
    );
    assert!(denied.is_err());
    let resume = project_proof(&w, &session(w.owner), Action::MergeQueueManage).await;
    w.review
        .set_queue_paused(&request("req-resume"), &resume, &branch("main"), false)
        .await
        .expect("resume");
    w.drive(&worker, &BTreeSet::new()).await;
    assert!(w.main_has("fa.txt"));
    let audited = count(
        &w.t,
        "SELECT count(*) AS n FROM forge.audit_log WHERE action IN \
         ('merge_queue.paused', 'merge_queue.resumed', 'merge_queue.enqueued')",
    )
    .await;
    assert_eq!(audited, 3);
}

#[tokio::test]
async fn a_migration_runs_alone_and_the_batch_stops_before_it() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    let mig = w
        .mr(
            "fm",
            &[("db/migrations/0001_add.sql", "CREATE TABLE t ();\n")],
        )
        .await;
    let b = w.mr("fb", &[("fb.txt", "x\n")]).await;
    for mr in [&a, &mig, &b] {
        w.enqueue(mr).await.expect("enqueue");
    }
    let sizes = w.drive(&w.worker("w1"), &BTreeSet::new()).await;
    assert_eq!(sizes, [1, 1, 1]);
    assert_eq!(w.entry_of(&mig).await.isolate, Some(Isolation::Migration));
    assert_eq!(w.entry_of(&a).await.isolate, None);
    for mr in [&a, &mig, &b] {
        assert_eq!(w.entry_of(mr).await.state, EntryState::Merged);
    }
}

#[tokio::test]
async fn a_risk_stop_entry_is_never_batched_with_others() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    let stop = w.mr("fs", &[("fs.txt", "x\n")]).await;
    let b = w.mr("fb", &[("fb.txt", "x\n")]).await;
    // Through forge-db's test helper: only forge-checks calls the check
    // commands (forge-checks tests/decided_callers.rs).
    forge_db::test_support::record_forge_check(
        &w.t.db,
        w.project,
        &oid(stop.head_sha.as_deref().expect("head")),
        &forge_db::checks::NewCheckRun {
            name: CheckName::parse(forge_core::checks::RISK_CHECK).expect("name"),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            summary: "1 stop".to_owned(),
            details_url: None,
            annotations: Vec::new(),
        },
    )
    .await;
    for mr in [&a, &stop, &b] {
        w.enqueue(mr).await.expect("enqueue");
    }
    let sizes = w.drive(&w.worker("w1"), &BTreeSet::new()).await;
    assert_eq!(sizes, [1, 1, 1], "the stop entry splits the queue");
    assert_eq!(w.entry_of(&stop).await.isolate, Some(Isolation::RiskStop));
}

#[tokio::test]
async fn a_merge_request_already_in_the_queue_is_refused() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.enqueue(&a).await.expect("enqueue");
    let again = w.enqueue(&a).await.expect_err("refused");
    assert_eq!(again.code(), ErrorCode::MergeQueueEntryRefused);
    assert!(again
        .context()
        .iter()
        .any(|(k, v)| *k == "reason" && v == "already_queued"));
    // Taking it out, then nothing to take out.
    let who = session(w.dev);
    let proof = w
        .mr_proof(&who, Action::MergeQueueDequeue, &a)
        .await
        .expect("proof");
    let removed = w
        .review
        .dequeue(&request("req-deq"), &proof)
        .await
        .expect("dequeue");
    assert_eq!(removed.state, EntryState::Removed);
    let none = w
        .review
        .dequeue(&request("req-deq2"), &proof)
        .await
        .expect_err("none");
    assert_eq!(none.code(), ErrorCode::MergeQueueEntryRefused);
    // An agent's token is refused before anything (as a merge).
    let agent = forge_auth::Principal::authenticated(
        w.dev,
        false,
        true,
        forge_auth::Credential::Token(vec![forge_core::Scope::MergeExecute]),
        forge_auth::AccountKind::Human,
    )
    .as_agent(true);
    let denied = w.mr_proof(&agent, Action::MergeQueueEnqueue, &a).await;
    assert_eq!(denied.expect_err("agent").code(), ErrorCode::Forbidden);
}

#[tokio::test]
async fn a_batch_past_its_deadline_is_reaped_and_requeued() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.enqueue(&a).await.expect("enqueue");
    let worker = w.worker("w1");
    for round in 1..=3 {
        let built = worker.tick().await.expect("tick").expect("due");
        assert_eq!(built.outcome, "built", "round {round}");
        w.t.exec_superuser(
            "UPDATE forge.merge_queue_batches SET deadline_at = now() - interval '1 second' \
             WHERE state = 'testing'",
        )
        .await;
        let reaped = worker.tick().await.expect("tick").expect("due");
        assert_eq!(reaped.outcome, "reaped", "round {round}");
        let batch = qdb::batch(&w.t.db, built.batch_id.expect("id"))
            .await
            .expect("read")
            .expect("batch");
        assert_eq!(batch.state, BatchState::Abandoned);
        assert_eq!(
            batch.error_code.as_deref(),
            Some(ErrorCode::MergeQueueStalled.id())
        );
    }
    // The third reap removes the entry for good.
    let entry = w.entry_of(&a).await;
    assert_eq!(entry.state, EntryState::Removed);
    assert_eq!(entry.reason.as_deref(), Some("stalled"));
    assert_eq!(
        entry.error_code.as_deref(),
        Some(ErrorCode::MergeQueueStalled.id())
    );
    assert_eq!(w.tip("main"), w.base);
}

#[tokio::test]
async fn two_workers_never_hold_one_queue() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.enqueue(&a).await.expect("enqueue");
    let (w1, w2) = (w.worker("w1"), w.worker("w2"));
    let (r1, r2) = tokio::join!(w1.tick(), w2.tick());
    let worked = [r1.expect("w1"), r2.expect("w2")]
        .into_iter()
        .flatten()
        .count();
    assert_eq!(worked, 1, "exactly one worker claimed the queue");
    // A lease held by another worker is never taken before it expires.
    let held = qdb::claim(&w.t.db, "other", Duration::from_secs(600))
        .await
        .expect("claim");
    let queue = w.queue_id().await;
    if held.is_none() {
        // Not due (just released): make it due, then hold it.
        w.t.exec_superuser("UPDATE forge.merge_queues SET next_run_at = now()")
            .await;
        qdb::claim(&w.t.db, "other", Duration::from_secs(600))
            .await
            .expect("claim")
            .expect("held");
    }
    assert!(w1.tick().await.expect("tick").is_none());
    // An expired lease is taken over (a worker that died).
    w.t.exec_superuser(&format!(
        "UPDATE forge.merge_queues SET lease_until = now() - interval '1 second' WHERE id = {queue}"
    ))
    .await;
    assert!(w2.tick().await.expect("tick").is_some());
}

#[tokio::test]
async fn a_worker_that_died_mid_landing_is_recovered() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    let b = w.mr("fb", &[("fb.txt", "x\n")]).await;
    w.enqueue(&a).await.expect("enqueue");
    w.enqueue(&b).await.expect("enqueue");
    let dying = w.worker("dying").with_crash_after_cas();
    let built = dying.tick().await.expect("tick").expect("built");
    let queue = w.queue_id().await;
    w.finish_pipeline(queue, &BTreeSet::new()).await;
    let crashed = dying
        .tick()
        .await
        .expect_err("the landing stops after the swap");
    assert_eq!(crashed.code(), ErrorCode::Internal);
    let batch = qdb::batch(&w.t.db, built.batch_id.expect("id"))
        .await
        .expect("read")
        .expect("batch");
    assert_eq!(batch.state, BatchState::Landing);
    assert_eq!(w.tip("main"), batch.train_sha.as_str(), "the swap happened");
    for mr in [&a, &b] {
        let entry = w.entry_of(mr).await;
        let attempt = merges::merge_attempt(&w.t.db, entry.merge_id.expect("written"))
            .await
            .expect("read")
            .expect("attempt");
        assert_eq!(attempt.state, MergeState::Executing);
    }
    // A fresh worker (the restart) records what is left.
    let restarted = w.worker("restarted");
    let recovered = restarted.tick().await.expect("tick").expect("due");
    assert_eq!(recovered.outcome, "recovered");
    for mr in [&a, &b] {
        assert_eq!(w.entry_of(mr).await.state, EntryState::Merged);
        assert_eq!(w.state_of(mr).await, forge_core::MergeRequestState::Merged);
    }
    let landed = qdb::batch(&w.t.db, batch.id)
        .await
        .expect("read")
        .expect("batch");
    assert_eq!(landed.state, BatchState::Landed);
}

#[tokio::test]
async fn a_landing_interrupted_before_the_swap_rebuilds() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.enqueue(&a).await.expect("enqueue");
    let worker = w.worker("w1");
    let built = worker.tick().await.expect("tick").expect("built");
    // A worker that stopped right after `testing → landing`.
    assert!(qdb::begin_landing(&w.t.db, built.batch_id.expect("id"))
        .await
        .expect("landing"));
    let recovered = worker.tick().await.expect("tick").expect("due");
    assert_eq!(recovered.outcome, "recovered");
    let old = qdb::batch(&w.t.db, built.batch_id.expect("id"))
        .await
        .expect("read")
        .expect("batch");
    assert_eq!(old.reason.as_deref(), Some("landing_interrupted"));
    assert_eq!(w.tip("main"), w.base);
    w.drive(&worker, &BTreeSet::new()).await;
    assert_eq!(w.entry_of(&a).await.state, EntryState::Merged);
}

#[tokio::test]
async fn a_new_version_pushed_while_queued_leaves_the_queue() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.enqueue(&a).await.expect("enqueue");
    // A new version of the merge request before its batch is built.
    let newer = commit(
        &w.path,
        &[w.base_files, &[("fa.txt", "y\n")]].concat(),
        Some(&w.base),
    );
    plumb(&w.path, &["update-ref", "refs/heads/fa", &newer], None);
    w.checked(a.id).await;
    let report = w.worker("w1").tick().await.expect("tick").expect("due");
    assert_eq!(report.outcome, "removed");
    let entry = w.entry_of(&a).await;
    assert_eq!(entry.state, EntryState::Removed);
    assert_eq!(entry.reason.as_deref(), Some("head_changed"));
    assert_eq!(
        entry.error_code.as_deref(),
        Some(ErrorCode::HeadChanged.id())
    );
}

#[tokio::test]
async fn the_queue_view_lists_entries_in_order() {
    let mut w = world().await;
    let mrs = four(&mut w).await;
    let view = w
        .review
        .merge_queue(w.project, &branch("main"), 20)
        .await
        .expect("view");
    let iids: Vec<i64> = view.live.iter().map(|e| e.iid).collect();
    assert_eq!(iids, mrs.iter().map(|m| m.iid).collect::<Vec<_>>());
    let (entry, position) = w
        .review
        .merge_queue_entry(mrs[2].id)
        .await
        .expect("read")
        .expect("entry");
    assert_eq!(entry.state, EntryState::Queued);
    assert_eq!(position, Some(3));
    assert!(view.batch.is_none());
    let _ = &w.owner;
}

/// Review HIGH 1 / HIGH 2: an entry whose batch is landing cannot be
/// dequeued, a worker that only knows the batch as `testing` cannot end
/// it, and the recovery records every entry the swap landed.
#[tokio::test]
async fn a_landing_batch_is_neither_dequeued_nor_ended_by_a_stale_worker() {
    let mut w = world().await;
    let a = w
        .mr(
            "fa",
            &[(
                "fa.txt", "x
",
            )],
        )
        .await;
    let b = w
        .mr(
            "fb",
            &[(
                "fb.txt", "x
",
            )],
        )
        .await;
    w.enqueue(&a).await.expect("enqueue");
    w.enqueue(&b).await.expect("enqueue");
    let dying = w.worker("dying").with_crash_after_cas();
    let built = dying.tick().await.expect("tick").expect("built");
    let queue = w.queue_id().await;
    w.finish_pipeline(queue, &BTreeSet::new()).await;
    dying.tick().await.expect_err("stops after the swap");
    let batch_id = built.batch_id.expect("id");
    // A person cannot take an entry out of a landing batch.
    let proof = w
        .mr_proof(&session(w.dev), Action::MergeQueueDequeue, &b)
        .await
        .expect("proof");
    let refused = w
        .review
        .dequeue(&request("req-deq-landing"), &proof)
        .await
        .expect_err("landing");
    assert_eq!(refused.code(), ErrorCode::MergeQueueEntryRefused);
    assert!(refused
        .context()
        .iter()
        .any(|(k, v)| *k == "reason" && v == "landing"));
    // A stale worker's poll (`testing`) cannot end it.
    let stale = qdb::BatchEnd {
        from: BatchState::Testing,
        state: BatchState::Abandoned,
        reason: "target_moved",
        error_code: None,
        removed: Vec::new(),
        reaped: false,
        batch_limit: None,
    };
    assert!(!qdb::end_batch(&w.t.db, batch_id, &stale)
        .await
        .expect("end"));
    // The recovery records both.
    let recovered = w
        .worker("restarted")
        .tick()
        .await
        .expect("tick")
        .expect("due");
    assert_eq!(recovered.outcome, "recovered");
    for mr in [&a, &b] {
        assert_eq!(w.entry_of(mr).await.state, EntryState::Merged);
        assert_eq!(w.state_of(mr).await, forge_core::MergeRequestState::Merged);
    }
}

/// Review MEDIUM (git): the landing's update-ref runs without hooks, so the
/// target's protection is decided again per entry: a target protected
/// above the enqueuer's role after the enqueue refuses the landing.
#[tokio::test]
async fn a_protected_target_refuses_a_landing_below_its_role() {
    let mut w = world().await;
    let a = w
        .mr(
            "fa",
            &[(
                "fa.txt", "x
",
            )],
        )
        .await;
    w.enqueue(&a).await.expect("enqueue");
    forge_db::protected_refs::create(
        &w.t.db,
        &system("req-protect"),
        w.project,
        &forge_core::RefPattern::parse("refs/heads/main").expect("pattern"),
        Role::Maintainer,
    )
    .await
    .expect("protect");
    w.drive(&w.worker("w1"), &BTreeSet::new()).await;
    let entry = w.entry_of(&a).await;
    assert_eq!(entry.state, EntryState::Removed);
    assert_eq!(entry.error_code.as_deref(), Some(ErrorCode::Forbidden.id()));
    assert_eq!(w.tip("main"), w.base, "the target never moved");
}

/// Review LOW: a merge request in the queue is not merged by hand.
#[tokio::test]
async fn a_queued_merge_request_cannot_be_merged_by_hand() {
    let mut w = world().await;
    let a = w
        .mr(
            "fa",
            &[(
                "fa.txt", "x
",
            )],
        )
        .await;
    w.enqueue(&a).await.expect("enqueue");
    let proof = w
        .mr_proof(&session(w.dev), Action::MergeRequestMerge, &a)
        .await
        .expect("proof");
    let refused = w
        .review
        .request_merge(
            &request("req-merge-queued"),
            CredentialRef::Session(w.session),
            &proof,
            ready(w.repo),
            &forge_review::MergeAsk {
                sha: oid(a.head_sha.as_deref().expect("head")),
                method: None,
                delete_source_branch: None,
                message: None,
            },
        )
        .await
        .expect_err("queued");
    assert_eq!(refused.code(), ErrorCode::MergeQueueEntryRefused);
    assert!(refused
        .context()
        .iter()
        .any(|(k, v)| *k == "reason" && v == "already_queued"));
}

// ── M4 C9: auto-merge (ADR-0017 Amendment 2026-11-13) ──

impl World {
    /// The auto-merge worker; `recheck` zero so every tick looks again.
    fn auto(&self) -> forge_review::AutoMerger {
        forge_review::AutoMerger::new(self.review.clone(), self.merger.clone()).with_limits(
            forge_review::AutoMergeLimits {
                recheck: Duration::ZERO,
                ..forge_review::AutoMergeLimits::default()
            },
        )
    }

    /// forge's own `forge/risk` run on `mr`'s head, and the
    /// `forge/doc-lint` success `check.spec_index` gives a head without
    /// documents (ADR-0030 Amendment 2026-11-17).
    async fn risk(&self, mr: &StoredMergeRequest, conclusion: CheckConclusion, summary: &str) {
        self.forge_check(mr, forge_core::checks::RISK_CHECK, conclusion, summary)
            .await;
        self.forge_check(
            mr,
            forge_core::checks::DOC_LINT_CHECK,
            CheckConclusion::Success,
            "No document problem at this commit.",
        )
        .await;
    }

    /// One forge-written check run on `mr`'s head.
    async fn forge_check(
        &self,
        mr: &StoredMergeRequest,
        name: &str,
        conclusion: CheckConclusion,
        summary: &str,
    ) {
        forge_db::test_support::record_forge_check(
            &self.t.db,
            self.project,
            &oid(mr.head_sha.as_deref().expect("head")),
            &forge_db::checks::NewCheckRun {
                name: CheckName::parse(name).expect("name"),
                status: CheckStatus::Completed,
                conclusion: Some(conclusion),
                summary: summary.to_owned(),
                details_url: None,
                annotations: Vec::new(),
            },
        )
        .await;
    }

    /// The auto-merge worker with another doc-lint wait (ADR-0030
    /// Amendment 2026-11-17).
    fn auto_waiting(&self, doc_lint_wait: Duration) -> forge_review::AutoMerger {
        forge_review::AutoMerger::new(self.review.clone(), self.merger.clone()).with_limits(
            forge_review::AutoMergeLimits {
                recheck: Duration::ZERO,
                doc_lint_wait,
                ..forge_review::AutoMergeLimits::default()
            },
        )
    }

    /// `check.spec_index` jobs asked for `mr`'s head (queued, running or
    /// done).
    async fn spec_index_jobs(&self, mr: &StoredMergeRequest) -> i64 {
        count(
            &self.t,
            &format!(
                "SELECT count(*) AS n FROM forge.jobs WHERE kind = 'check.spec_index'                  AND payload->>'head_sha' = '{}'",
                mr.head_sha.as_deref().expect("head")
            ),
        )
        .await
    }

    /// What auto-merge recorded for `mr` (state, class, reason, detail).
    async fn auto_state(
        &self,
        mr: &StoredMergeRequest,
    ) -> Option<(String, Option<String>, String, Option<String>)> {
        self.review
            .auto_merge_state(mr.id)
            .await
            .expect("read")
            .map(|s| {
                (
                    s.state,
                    s.class.map(|c| c.as_str().to_owned()),
                    s.reason,
                    s.detail,
                )
            })
    }

    async fn live_entry(&self, mr: &StoredMergeRequest) -> Option<StoredQueueEntry> {
        self.review
            .merge_queue_entry(mr.id)
            .await
            .expect("read")
            .map(|(e, _)| e)
            .filter(|e| e.state.is_live())
    }
}

/// A project created after C9 has no row: `full`. A mergeable merge
/// request whose forge/risk is clear is queued by the auto-merge principal
/// (credential `auto_merge`, on behalf of its author, audited
/// `merge_queue.auto_enqueued` with actor system) and lands through the
/// queue.
#[tokio::test]
async fn a_full_project_queues_and_lands_a_mergeable_merge_request() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    let auto = w.auto();
    // No forge/risk answer yet: it waits, nothing is queued.
    auto.tick().await.expect("tick");
    assert_eq!(
        w.auto_state(&a).await,
        Some(("waiting".to_owned(), None, "risk_pending".to_owned(), None))
    );
    assert!(w.live_entry(&a).await.is_none());
    w.risk(&a, CheckConclusion::Success, "No risk found").await;
    let report = auto.tick().await.expect("tick");
    assert_eq!(report.queued, 1, "{report:?}");
    let entry = w.live_entry(&a).await.expect("queued");
    assert_eq!(entry.credential, CredentialRef::AutoMerge(w.project));
    assert_eq!(entry.enqueued_by, a.author);
    assert_eq!(
        count(
            &w.t,
            "SELECT count(*) AS n FROM forge.audit_log WHERE action = 'merge_queue.auto_enqueued' \
             AND actor_kind = 'system'",
        )
        .await,
        1
    );
    w.drive(&w.worker("w1"), &BTreeSet::new()).await;
    assert_eq!(w.state_of(&a).await, forge_core::MergeRequestState::Merged);
    assert!(w.main_has("fa.txt"));
    let attempt = merges::merge_attempt(&w.t.db, w.entry_of(&a).await.merge_id.expect("merge"))
        .await
        .expect("read")
        .expect("attempt");
    assert_eq!(attempt.credential, CredentialRef::AutoMerge(w.project));
    assert_eq!(attempt.requested_by, a.author);
    // Once merged, auto-merge forgets it.
    auto.tick().await.expect("tick");
    assert_eq!(w.auto_state(&a).await, None);
}

/// Load test 2026-11-17 F5 (ADR-0030 Amendment 2026-11-17): a new
/// project (`full`, no required checks) merged a document whose
/// forge/doc-lint failed. Now: no doc-lint yet waits, a failed doc-lint
/// stops with its one line (FG-REVIEW-0026, `program_breakage`,
/// `doc_lint_failed`, detail `forge/doc-lint`) and nothing is queued; a
/// new head whose doc-lint succeeds is queued.
#[tokio::test]
async fn a_failed_doc_lint_stops_auto_merge_on_a_project_without_required_checks() {
    let mut w = world().await;
    let a = w
        .mr(
            "doc",
            &[(
                "docs/spec.md",
                "---
doctype: spec
---
",
            )],
        )
        .await;
    let auto = w.auto();
    w.forge_check(
        &a,
        forge_core::checks::RISK_CHECK,
        CheckConclusion::Success,
        "No risk found",
    )
    .await;
    auto.tick().await.expect("tick");
    assert_eq!(
        w.auto_state(&a).await,
        Some((
            "waiting".to_owned(),
            None,
            "doc_lint_pending".to_owned(),
            None
        )),
        "risk alone is not enough: the documents are not linted yet"
    );
    assert!(w.live_entry(&a).await.is_none());
    // Nothing answers this head (no subscriber in this world, like a head
    // from before the deploy): auto-merge asks for the run itself, once.
    assert_eq!(w.spec_index_jobs(&a).await, 1, "asked for");
    auto.tick().await.expect("tick");
    assert_eq!(w.spec_index_jobs(&a).await, 1, "deduped while queued");
    w.forge_check(
        &a,
        forge_core::checks::DOC_LINT_CHECK,
        CheckConclusion::Failure,
        "55 document problem(s) [FG-DOC-0001]",
    )
    .await;
    let report = auto.tick().await.expect("tick");
    assert_eq!(report.stopped, 1, "{report:?}");
    assert_eq!(
        w.auto_state(&a).await,
        Some((
            "stopped".to_owned(),
            Some("program_breakage".to_owned()),
            "doc_lint_failed".to_owned(),
            Some("forge/doc-lint".to_owned()),
        ))
    );
    assert!(w.live_entry(&a).await.is_none(), "never queued");
    assert_eq!(w.state_of(&a).await, forge_core::MergeRequestState::Open);
    // The lint passes on the same head (e.g. a migration date lowered the
    // broken references): auto-merge goes on.
    w.forge_check(
        &a,
        forge_core::checks::DOC_LINT_CHECK,
        CheckConclusion::Success,
        "No document problem at this commit.",
    )
    .await;
    let report = auto.tick().await.expect("tick");
    assert_eq!(report.queued, 1, "{report:?}");
    assert!(w.live_entry(&a).await.is_some());
}

/// Review 2026-11-17: never an endless wait. A head whose doc-lint never
/// arrives stops `not_assessed` / `doc_lint_missing` past the wait and stays
/// stopped (no new asking, no flapping back to a wait); a run that arrives
/// later still lets it go on.
#[tokio::test]
async fn a_doc_lint_that_never_arrives_stops_with_doc_lint_missing() {
    let mut w = world().await;
    let a = w
        .mr(
            "late",
            &[(
                "late.txt", "x
",
            )],
        )
        .await;
    w.forge_check(
        &a,
        forge_core::checks::RISK_CHECK,
        CheckConclusion::Success,
        "No risk found",
    )
    .await;
    let auto = w.auto_waiting(Duration::ZERO);
    auto.tick().await.expect("tick");
    assert_eq!(
        w.auto_state(&a).await,
        Some((
            "waiting".to_owned(),
            None,
            "doc_lint_pending".to_owned(),
            None
        )),
        "a first look waits and asks"
    );
    assert_eq!(w.spec_index_jobs(&a).await, 1);
    let missing = Some((
        "stopped".to_owned(),
        Some("not_assessed".to_owned()),
        "doc_lint_missing".to_owned(),
        Some("forge/doc-lint".to_owned()),
    ));
    auto.tick().await.expect("tick");
    assert_eq!(w.auto_state(&a).await, missing, "past the wait");
    auto.tick().await.expect("tick");
    assert_eq!(w.auto_state(&a).await, missing, "stays stopped");
    assert!(w.live_entry(&a).await.is_none());
    w.forge_check(
        &a,
        forge_core::checks::DOC_LINT_CHECK,
        CheckConclusion::Success,
        "No document problem at this commit.",
    )
    .await;
    let report = auto.tick().await.expect("tick");
    assert_eq!(report.queued, 1, "{report:?}");
}

/// Review 2026-11-17: a lint run that itself failed (`error`) never opens
/// the gate: it is asked for again, then stops `doc_lint_error`.
#[tokio::test]
async fn an_errored_doc_lint_is_asked_again_then_stops_with_doc_lint_error() {
    let mut w = world().await;
    let a = w
        .mr(
            "err",
            &[(
                "err.txt", "x
",
            )],
        )
        .await;
    w.forge_check(
        &a,
        forge_core::checks::RISK_CHECK,
        CheckConclusion::Success,
        "No risk found",
    )
    .await;
    w.forge_check(
        &a,
        forge_core::checks::DOC_LINT_CHECK,
        CheckConclusion::Error,
        "forge/doc-lint could not be evaluated [FG-WEB-0002]",
    )
    .await;
    let auto = w.auto_waiting(Duration::ZERO);
    auto.tick().await.expect("tick");
    assert_eq!(
        w.auto_state(&a).await,
        Some((
            "waiting".to_owned(),
            None,
            "doc_lint_pending".to_owned(),
            None
        )),
        "an error is no pass"
    );
    assert_eq!(w.spec_index_jobs(&a).await, 1, "asked again");
    auto.tick().await.expect("tick");
    assert_eq!(
        w.auto_state(&a).await,
        Some((
            "stopped".to_owned(),
            Some("not_assessed".to_owned()),
            "doc_lint_error".to_owned(),
            Some("forge/doc-lint".to_owned()),
        ))
    );
    assert!(w.live_entry(&a).await.is_none());
}

/// FG-REVIEW-0026 against real rows: each stop class of forge/risk keeps
/// the merge request out of the queue, with its class and rule.
#[tokio::test]
async fn every_stop_class_keeps_the_merge_request_out_of_the_queue() {
    let mut w = world().await;
    let cases = [
        ("fd", "sql_drop", "data_loss"),
        ("fl", "secret_file", "leak"),
        ("fp", "agent_config", "developer_pc"),
        ("fm", "mass_deletion_lines", "program_breakage"),
    ];
    let mut mrs = Vec::new();
    for (name, rule, _) in cases {
        let mr = w.mr(name, &[(&format!("{name}.txt"), "x\n")]).await;
        let summary = format!(
            "STOP: 1 stop, 0 warn [FG-REVIEW-0023].\ntarget main (1 changed file(s)):\n- stop {rule} {name}.txt [FG-REVIEW-0023]"
        );
        w.risk(&mr, CheckConclusion::Failure, &summary).await;
        mrs.push(mr);
    }
    // forge/risk errored: the head cannot be shown safe.
    let e = w.mr("fe", &[("fe.txt", "x\n")]).await;
    w.risk(&e, CheckConclusion::Error, "evaluation failed")
        .await;
    let report = w.auto().tick().await.expect("tick");
    assert_eq!(report.stopped, 5, "{report:?}");
    assert_eq!(report.queued, 0);
    for ((_, rule, class), mr) in cases.iter().zip(&mrs) {
        assert_eq!(
            w.auto_state(mr).await,
            Some((
                "stopped".to_owned(),
                Some((*class).to_owned()),
                "risk_stop".to_owned(),
                Some((*rule).to_owned())
            )),
            "{rule}"
        );
        assert!(w.live_entry(mr).await.is_none(), "{rule} never queued");
    }
    let (state, class, _, _) = w.auto_state(&e).await.expect("state");
    assert_eq!(
        (state.as_str(), class.as_deref()),
        ("stopped", Some("not_assessed"))
    );
    let codes = count(
        &w.t,
        "SELECT count(*) AS n FROM forge.auto_merge_states WHERE error_code = 'FG-REVIEW-0026'",
    )
    .await;
    assert_eq!(codes, 5);
}

/// A warning never stops auto-merge: the merge request is queued with the
/// warning noted, and lands.
#[tokio::test]
async fn a_warning_does_not_stop_auto_merge() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.risk(
        &a,
        CheckConclusion::Neutral,
        "WARN: 0 stop, 1 warn [FG-REVIEW-0024].\n- warn dependency_change Cargo.toml",
    )
    .await;
    w.auto().tick().await.expect("tick");
    assert_eq!(
        w.auto_state(&a).await,
        Some((
            "queued".to_owned(),
            None,
            "queued_with_warning".to_owned(),
            None
        ))
    );
    w.drive(&w.worker("w1"), &BTreeSet::new()).await;
    assert_eq!(w.state_of(&a).await, forge_core::MergeRequestState::Merged);
}

/// FG-REVIEW-0027: the project's emergency stop (a Maintainer's, audited)
/// queues nothing and holds the auto-merge entries already queued — they
/// stay queued while a person's entry still lands; resuming lets them
/// land. The instance's stop holds them alike.
#[tokio::test]
async fn the_emergency_stop_pauses_auto_merge_and_its_queue_entries() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    let b = w.mr("fb", &[("fb.txt", "x\n")]).await;
    let person = w.mr("fc", &[("fc.txt", "x\n")]).await;
    w.risk(&a, CheckConclusion::Success, "ok").await;
    let auto = w.auto();
    auto.tick().await.expect("tick");
    assert!(w.live_entry(&a).await.is_some(), "a queued by auto-merge");
    // olga (Owner) stops the project's auto-merge.
    let proof = project_proof(&w, &session(w.owner), Action::AutoMergeStopToggle).await;
    let (_, settings) = w
        .review
        .set_auto_merge_stop(&request("req-stop"), &proof, true)
        .await
        .expect("stop");
    assert!(settings.project_stop.is_some());
    assert_eq!(
        count(
            &w.t,
            "SELECT count(*) AS n FROM forge.audit_log WHERE action = 'auto_merge.stopped'",
        )
        .await,
        1
    );
    w.risk(&b, CheckConclusion::Success, "ok").await;
    w.enqueue(&person).await.expect("a person's entry");
    auto.tick().await.expect("tick");
    assert!(w.live_entry(&b).await.is_none(), "nothing new is queued");
    let (state, class, reason, _) = w.auto_state(&b).await.expect("state");
    assert_eq!(
        (state.as_str(), class.as_deref(), reason.as_str()),
        ("stopped", Some("emergency_stop"), "project_stopped")
    );
    // The queue stays due while the held entry waits: tick a bounded
    // number of times (the person's entry lands meanwhile).
    let worker = w.worker("w1");
    let queue = w.queue_id().await;
    for _ in 0..12 {
        worker.tick().await.expect("tick");
        w.finish_pipeline(queue, &BTreeSet::new()).await;
    }
    assert_eq!(
        w.state_of(&person).await,
        forge_core::MergeRequestState::Merged
    );
    assert_eq!(w.state_of(&a).await, forge_core::MergeRequestState::Open);
    assert_eq!(
        w.live_entry(&a).await.map(|e| e.state),
        Some(EntryState::Queued),
        "held, not removed"
    );
    // Resumed: both land.
    let (_, settings) = w
        .review
        .set_auto_merge_stop(&request("req-resume"), &proof, false)
        .await
        .expect("resume");
    assert!(settings.project_stop.is_none());
    // `main` moved (the person's merge): b's mergeability is checked again,
    // as the mergeability job does after a push to the target.
    w.checked(b.id).await;
    auto.tick().await.expect("tick");
    w.drive(&w.worker("w1"), &BTreeSet::new()).await;
    let (ea, eb) = (w.entry_of(&a).await, w.review.merge_queue_entry(b.id).await);
    assert_eq!(
        w.state_of(&a).await,
        forge_core::MergeRequestState::Merged,
        "{ea:?} {:?}",
        w.auto_state(&a).await
    );
    assert_eq!(
        w.state_of(&b).await,
        forge_core::MergeRequestState::Merged,
        "{eb:?} {:?}",
        w.auto_state(&b).await
    );
    // The instance's stop holds a new one too.
    let d = w.mr("fd", &[("fd.txt", "y\n")]).await;
    w.risk(&d, CheckConclusion::Success, "ok").await;
    w.t.exec_superuser("UPDATE forge.auto_merge_instance SET stopped_at = now() WHERE id = 1")
        .await;
    auto.tick().await.expect("tick");
    let (_, class, reason, _) = w.auto_state(&d).await.expect("state");
    assert_eq!(
        (class.as_deref(), reason.as_str()),
        (Some("emergency_stop"), "instance_stopped")
    );
    assert!(w.live_entry(&d).await.is_none());
}

/// A Developer can neither stop auto-merge nor change the mode; the Owner
/// turns it off and auto-merge leaves the project alone (no line).
#[tokio::test]
async fn only_the_owner_changes_the_mode_and_off_means_nothing_automatic() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.risk(&a, CheckConclusion::Success, "ok").await;
    let dev = session(w.dev);
    for action in [Action::AutoMergeStopToggle, Action::AutoMergeSettingsManage] {
        let project = loaded(&w.t, &dev, w.project).await;
        let denied = prove(&dev, action, ProjectCtx::new(project)).expect_err("denied");
        assert_eq!(denied.code(), ErrorCode::Forbidden, "{action:?}");
    }
    let before = w.review.auto_merge_settings(w.project).await.expect("read");
    assert_eq!(before.mode, forge_core::auto_merge::AutoMergeMode::Full);
    assert!(!before.stored, "a new project has no row: full");
    let proof = project_proof(&w, &session(w.owner), Action::AutoMergeSettingsManage).await;
    let (_, after) = w
        .review
        .set_auto_merge_mode(
            &request("req-mode"),
            &proof,
            forge_core::auto_merge::AutoMergeMode::Off,
        )
        .await
        .expect("mode");
    assert_eq!(after.mode, forge_core::auto_merge::AutoMergeMode::Off);
    w.auto().tick().await.expect("tick");
    assert_eq!(w.auto_state(&a).await, None);
    assert!(w.live_entry(&a).await.is_none());
}

/// A person who takes the auto-merge principal's entry out of the queue
/// keeps that head away from auto-merge (`held`).
#[tokio::test]
async fn a_person_who_dequeues_an_auto_merge_entry_holds_that_head() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.risk(&a, CheckConclusion::Success, "ok").await;
    let auto = w.auto();
    auto.tick().await.expect("tick");
    let proof = w
        .mr_proof(&session(w.dev), Action::MergeQueueDequeue, &a)
        .await
        .expect("proof");
    w.review
        .dequeue(&request("req-deq-auto"), &proof)
        .await
        .expect("dequeue");
    auto.tick().await.expect("tick");
    assert_eq!(
        w.auto_state(&a).await,
        Some((
            "held".to_owned(),
            None,
            "dequeued_by_person".to_owned(),
            None
        ))
    );
    assert!(w.live_entry(&a).await.is_none());
}

/// C9 security review (HIGH 2): the landing decides forge/risk again for
/// an auto-merge entry. A stop recorded after the enqueue (a new rule run, a
/// late finding) keeps it out of the target: the entry leaves with
/// FG-REVIEW-0026 and auto-merge shows the stop.
#[tokio::test]
async fn a_risk_stop_recorded_after_the_enqueue_never_lands() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.risk(&a, CheckConclusion::Success, "No risk found").await;
    let auto = w.auto();
    auto.tick().await.expect("tick");
    assert!(w.live_entry(&a).await.is_some(), "queued while clear");
    w.risk(
        &a,
        CheckConclusion::Failure,
        "STOP: 1 stop, 0 warn.\n- stop sql_drop db/x.sql:3 [FG-REVIEW-0023]",
    )
    .await;
    let worker = w.worker("w1");
    let queue = w.queue_id().await;
    for _ in 0..8 {
        worker.tick().await.expect("tick");
        w.finish_pipeline(queue, &BTreeSet::new()).await;
    }
    assert_eq!(w.state_of(&a).await, forge_core::MergeRequestState::Open);
    assert!(!w.main_has("fa.txt"), "a stopped head never lands");
    let entry = w.entry_of(&a).await;
    assert_eq!(entry.state, EntryState::Removed);
    assert_eq!(
        entry.error_code.as_deref(),
        Some(ErrorCode::AutoMergeStopped.id())
    );
    auto.tick().await.expect("tick");
    let (state, class, _, detail) = w.auto_state(&a).await.expect("state");
    assert_eq!(
        (state.as_str(), class.as_deref(), detail.as_deref()),
        ("stopped", Some("data_loss"), Some("sql_drop"))
    );
}

/// C9 security review (HIGH 1): `neutral` with a part of the head not
/// assessed (the content scan's bound) is `not_assessed`, never a warning.
#[tokio::test]
async fn a_partly_assessed_head_is_stopped_not_queued() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.risk(
        &a,
        CheckConclusion::Neutral,
        "WARN: 0 stop, 1 warn.\n- warn content_not_scanned 61 file(s) [FG-REVIEW-0025]",
    )
    .await;
    w.auto().tick().await.expect("tick");
    let (state, class, reason, detail) = w.auto_state(&a).await.expect("state");
    assert_eq!(
        (
            state.as_str(),
            class.as_deref(),
            reason.as_str(),
            detail.as_deref()
        ),
        (
            "stopped",
            Some("not_assessed"),
            "risk_stop",
            Some("content_not_scanned")
        )
    );
    assert!(w.live_entry(&a).await.is_none());
}

// ── M4 close: the merge result and merge.allow_full_auto ──

/// `n` distinct lines tagged `tag`.
fn lines(n: usize, tag: &str) -> String {
    (0..n).map(|i| format!("{tag} line {i}\n")).collect()
}

impl World {
    /// `main` moved to a commit holding `files` besides `README.md`; the
    /// merge requests of [`World::mr`] are built on it from now on (a merge
    /// request's tree is `README.md` and its own files: what it leaves out
    /// of `files` it deletes).
    fn rebase_main(&mut self, files: &[(&str, &str)]) {
        let mut all = self.base_files.to_vec();
        all.extend_from_slice(files);
        let next = commit(&self.path, &all, Some(&self.base));
        plumb(&self.path, &["update-ref", "refs/heads/main", &next], None);
        self.base = next;
        self.browser.invalidate(self.repo);
    }

    /// The real rules on the diff from `main`'s base to `result`.
    async fn judged(&self, result: &str) -> forge_core::auto_merge::RiskVerdict {
        let main = branch("main");
        let base = oid(&self.base);
        let result = oid(result);
        self.rules()
            .assess_merge_result(forge_core::auto_merge::MergeResultRange {
                project: self.project,
                repo: self.repo,
                target: &main,
                base: &base,
                result: &result,
            })
            .await
            .expect("assessed")
    }
}

/// Two merge requests that each delete 300 of `main`'s 601 lines: each is
/// clean under forge/risk's rules (under 500 lines), together they are a
/// mass deletion (600 lines, more than 30 %). Queued by auto-merge, they are
/// tested as one batch; the merge result of the second step is judged with
/// the same rules before the train lands, so the second one stops
/// (program breakage, `FG-REVIEW-0026 reason=merge_result_program_breakage`)
/// and the first lands alone.
#[tokio::test]
async fn two_clean_auto_merges_that_delete_too_much_together_stop_the_second() {
    let mut w = world().await;
    let a_txt = lines(300, "a");
    let b_txt = lines(300, "b");
    w.rebase_main(&[("a.txt", &a_txt), ("b.txt", &b_txt)]);
    let a = w.mr("fa", &[("b.txt", &b_txt)]).await; // deletes a.txt
    let b = w.mr("fb", &[("a.txt", &a_txt)]).await; // deletes b.txt
    for mr in [&a, &b] {
        assert_eq!(
            w.judged(mr.head_sha.as_deref().expect("head")).await,
            forge_core::auto_merge::RiskVerdict::Clear { warned: false },
            "each alone is clean"
        );
        w.risk(mr, CheckConclusion::Success, "No risk found").await;
    }
    let auto = w.auto();
    auto.tick().await.expect("tick");
    assert!(w.live_entry(&a).await.is_some(), "a queued by auto-merge");
    assert!(w.live_entry(&b).await.is_some(), "b queued by auto-merge");
    let sizes = w.drive(&w.worker("w1"), &BTreeSet::new()).await;
    assert_eq!(
        sizes.first(),
        Some(&2),
        "one batch of both first: {sizes:?}"
    );
    assert_eq!(w.state_of(&a).await, forge_core::MergeRequestState::Merged);
    assert_eq!(w.state_of(&b).await, forge_core::MergeRequestState::Open);
    assert!(!w.main_has("a.txt"), "a landed");
    assert!(w.main_has("b.txt"), "b never landed");
    let entry = w.entry_of(&b).await;
    assert_eq!(entry.state, EntryState::Removed);
    assert_eq!(
        entry.reason.as_deref(),
        Some("merge_result_program_breakage")
    );
    assert_eq!(
        entry.error_code.as_deref(),
        Some(ErrorCode::AutoMergeStopped.id())
    );
    assert_eq!(
        count(
            &w.t,
            "SELECT count(*) AS n FROM forge.merge_queue_batches WHERE reason = 'merge_result_risk'",
        )
        .await,
        1
    );
    // The merge request's line names the class; the same head stays out.
    auto.tick().await.expect("tick");
    assert_eq!(
        w.auto_state(&b).await,
        Some((
            "stopped".to_owned(),
            Some("program_breakage".to_owned()),
            "merge_result_risk".to_owned(),
            None
        ))
    );
    assert!(w.live_entry(&b).await.is_none());
}

/// The same two changes queued by a person both land: auto-merge's stop
/// classes never stop a person's merge (the merge result is judged for
/// auto-merge entries only).
#[tokio::test]
async fn a_persons_batch_is_not_stopped_by_its_merge_result() {
    let mut w = world().await;
    let a_txt = lines(300, "a");
    let b_txt = lines(300, "b");
    w.rebase_main(&[("a.txt", &a_txt), ("b.txt", &b_txt)]);
    // A project whose auto-merge does not act: dave queues both himself.
    let a = w.mr("fa", &[("b.txt", &b_txt)]).await;
    let b = w.mr("fb", &[("a.txt", &a_txt)]).await;
    w.enqueue(&a).await.expect("a queued");
    w.enqueue(&b).await.expect("b queued");
    let sizes = w.drive(&w.worker("w1"), &BTreeSet::new()).await;
    assert_eq!(sizes, vec![2], "one batch");
    assert_eq!(w.state_of(&a).await, forge_core::MergeRequestState::Merged);
    assert_eq!(w.state_of(&b).await, forge_core::MergeRequestState::Merged);
    assert!(!w.main_has("a.txt") && !w.main_has("b.txt"));
    // The real rules do see the combination as a stop.
    let tip = w.tip("main");
    assert!(matches!(
        w.judged(&tip).await,
        forge_core::auto_merge::RiskVerdict::Stop {
            class: forge_core::auto_merge::StopClass::ProgramBreakage,
            rule: Some("mass_deletion_lines"),
        }
    ));
}

/// FG-REVIEW-0032: while an administrator does not allow full auto-merge,
/// an Owner cannot choose `full`; a project already `full` merges only by a
/// person — its merge requests are `held reason=full_auto_not_allowed`, its
/// queued auto-merge entries leave the queue — and `conditional` still
/// acts. The change is audited; only an administrator makes it.
#[tokio::test]
async fn full_cannot_be_chosen_while_the_instance_does_not_allow_it() {
    use forge_auth::InstanceCtx;
    use forge_core::auto_merge::AutoMergeMode;
    let mut w = world().await;
    let mut ada = forge_db::users::NewUser::human("ada", "Ada", "ada@example.test");
    ada.is_admin = true;
    let admin = forge_db::users::create(&w.t.db, &system("req-user-ada"), &ada)
        .await
        .expect("ada")
        .user_id;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    w.risk(&a, CheckConclusion::Success, "No risk found").await;
    let auto = w.auto();
    auto.tick().await.expect("tick");
    assert!(w.live_entry(&a).await.is_some(), "queued while allowed");
    // Only an administrator changes it.
    let denied = prove(
        &session(w.owner),
        Action::AutoMergeFullAutoManage,
        InstanceCtx,
    )
    .expect_err("an Owner is no administrator");
    assert_eq!(denied.code(), ErrorCode::Forbidden);
    let admin_session = Principal::authenticated(
        admin,
        true,
        true,
        forge_auth::Credential::Session,
        forge_auth::AccountKind::Human,
    );
    let proof =
        prove(&admin_session, Action::AutoMergeFullAutoManage, InstanceCtx).expect("allowed");
    let (outcome, setting) = w
        .review
        .set_full_auto_allowed(&request("req-full-off"), &proof, false)
        .await
        .expect("disallow");
    assert_eq!(outcome, forge_review::AutoMergeOutcome::Changed);
    assert!(!setting.allowed);
    assert_eq!(setting.changed.as_ref().and_then(|m| m.by), Some(admin));
    assert_eq!(
        count(
            &w.t,
            "SELECT count(*) AS n FROM forge.audit_log \
             WHERE action = 'auto_merge.allow_full_auto_changed' AND resource_type = 'instance'",
        )
        .await,
        1
    );
    // Held, with the reason on the merge request's line.
    auto.tick().await.expect("tick");
    assert_eq!(
        w.auto_state(&a).await,
        Some((
            "held".to_owned(),
            None,
            "full_auto_not_allowed".to_owned(),
            None
        ))
    );
    let settings = w.review.auto_merge_settings(w.project).await.expect("read");
    assert_eq!(settings.mode, AutoMergeMode::Full);
    assert_eq!(settings.effective_mode(), AutoMergeMode::Reserve);
    // The queued auto-merge entry leaves the queue; nothing lands.
    w.drive(&w.worker("w1"), &BTreeSet::new()).await;
    assert_eq!(w.state_of(&a).await, forge_core::MergeRequestState::Open);
    let entry = w.entry_of(&a).await;
    assert_eq!(entry.state, EntryState::Removed);
    assert_eq!(entry.reason.as_deref(), Some("full_auto_not_allowed"));
    // The Owner cannot choose full; conditional is fine.
    let owner = project_proof(&w, &session(w.owner), Action::AutoMergeSettingsManage).await;
    let refused = w
        .review
        .set_auto_merge_mode(&request("req-mode-full"), &owner, AutoMergeMode::Full)
        .await
        .expect_err("full is not allowed");
    assert_eq!(refused.code(), ErrorCode::AutoMergeFullNotAllowed);
    let (_, conditional) = w
        .review
        .set_auto_merge_mode(
            &request("req-mode-cond"),
            &owner,
            AutoMergeMode::Conditional,
        )
        .await
        .expect("conditional");
    assert_eq!(conditional.effective_mode(), AutoMergeMode::Conditional);
    // Allowed again, full can be chosen.
    let (_, setting) = w
        .review
        .set_full_auto_allowed(&request("req-full-on"), &proof, true)
        .await
        .expect("allow");
    assert!(setting.allowed);
    let (_, full) = w
        .review
        .set_auto_merge_mode(&request("req-mode-full-2"), &owner, AutoMergeMode::Full)
        .await
        .expect("full");
    assert_eq!(full.effective_mode(), AutoMergeMode::Full);
}

/// Review MEDIUM (toggle race): an administrator takes `full` away after
/// the landing decided the batch and fenced its attempts, before the target
/// moves. The auto-merge entry never lands (it leaves the queue with
/// `full_auto_not_allowed`); the person's entry goes back and lands alone.
#[tokio::test]
async fn a_toggle_after_the_fence_keeps_the_auto_entry_from_landing() {
    let mut w = world().await;
    let mut ada = forge_db::users::NewUser::human("ada", "Ada", "ada@example.test");
    ada.is_admin = true;
    let admin = forge_db::users::create(&w.t.db, &system("req-user-ada"), &ada)
        .await
        .expect("ada")
        .user_id;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    let b = w.mr("fb", &[("fb.txt", "x\n")]).await;
    w.risk(&a, CheckConclusion::Success, "No risk found").await;
    w.auto().tick().await.expect("tick");
    assert!(w.live_entry(&a).await.is_some(), "a queued by auto-merge");
    w.enqueue(&b).await.expect("b queued by dave");
    let db = w.t.db.clone();
    let hook: forge_review::AfterFence = Arc::new(move || {
        let db = db.clone();
        Box::pin(async move {
            let (_changed, _setting, ()) = forge_db::review::auto_merge::set_full_auto_decided(
                &db,
                &system("req-race"),
                admin,
                false,
                |_| Ok::<(), forge_errors::ForgeError>(()),
            )
            .await
            .expect("toggle");
        })
    });
    let worker = w.worker("w1").with_after_fence(hook);
    let sizes = w.drive(&worker, &BTreeSet::new()).await;
    assert_eq!(
        sizes.first(),
        Some(&2),
        "both tested together first: {sizes:?}"
    );
    assert_eq!(w.state_of(&a).await, forge_core::MergeRequestState::Open);
    assert!(!w.main_has("fa.txt"), "no auto entry landed");
    let entry = w.entry_of(&a).await;
    assert_eq!(entry.state, EntryState::Removed);
    assert_eq!(entry.reason.as_deref(), Some("full_auto_not_allowed"));
    assert_eq!(w.state_of(&b).await, forge_core::MergeRequestState::Merged);
    assert!(w.main_has("fb.txt"), "the person's entry landed");
    // The fenced attempt of the first batch never applied.
    assert_eq!(
        count(
            &w.t,
            "SELECT count(*) AS n FROM forge.merge_request_merges WHERE state = 'applied' \
             AND credential_kind = 'auto_merge'",
        )
        .await,
        0
    );
}

/// An assessor that never answers (a git or database failure each time).
struct Failing;

impl forge_core::auto_merge::MergeResultAssessor for Failing {
    fn assess<'a>(
        &'a self,
        _: forge_core::auto_merge::MergeResultRange<'a>,
    ) -> forge_core::auto_merge::MergeResultFuture<'a> {
        Box::pin(async {
            Err(forge_errors::ForgeError::new(ErrorCode::RequestTimeout)
                .with_context("operation", "risk_merge_result"))
        })
    }
}

/// Review MEDIUM (stall): a merge result that cannot be judged three times
/// in a row removes the batch's auto-merge entries (`FG-REVIEW-0026
/// reason=merge_result_unavailable`, `not_assessed` on the line); the
/// person's entry lands without them.
#[tokio::test]
async fn a_merge_result_that_cannot_be_judged_releases_the_peoples_entries() {
    let mut w = world().await;
    let a = w.mr("fa", &[("fa.txt", "x\n")]).await;
    let b = w.mr("fb", &[("fb.txt", "x\n")]).await;
    w.risk(&a, CheckConclusion::Success, "No risk found").await;
    let auto = w.auto();
    auto.tick().await.expect("tick");
    w.enqueue(&b).await.expect("b queued by dave");
    let worker =
        MergeQueue::new(w.merger.clone(), "w1", Arc::new(Failing)).with_limits(QueueLimits {
            poll: Duration::ZERO,
            idle: Duration::ZERO,
            ..QueueLimits::default()
        });
    let queue = w.queue_id().await;
    let mut failed = 0;
    for _ in 0..40 {
        match worker.tick().await {
            Ok(None) => break,
            Ok(Some(_)) => {}
            Err(e) => {
                assert_eq!(e.code(), ErrorCode::RequestTimeout);
                failed += 1;
            }
        }
        w.finish_pipeline(queue, &BTreeSet::new()).await;
    }
    assert_eq!(
        failed,
        i32::try_from(forge_review::MERGE_RESULT_MAX_FAILURES - 1).expect("small"),
        "the first failures are returned, the last one decides"
    );
    let entry = w.entry_of(&a).await;
    assert_eq!(entry.state, EntryState::Removed);
    assert_eq!(entry.reason.as_deref(), Some("merge_result_unavailable"));
    assert_eq!(
        entry.error_code.as_deref(),
        Some(ErrorCode::AutoMergeStopped.id())
    );
    assert!(!w.main_has("fa.txt"));
    assert_eq!(w.state_of(&b).await, forge_core::MergeRequestState::Merged);
    auto.tick().await.expect("tick");
    let (state, class, reason, _) = w.auto_state(&a).await.expect("state");
    assert_eq!(
        (state.as_str(), class.as_deref(), reason.as_str()),
        ("stopped", Some("not_assessed"), "merge_result_unavailable")
    );
}

/// Review LOW: a person's entry that makes the merge result a stop cuts the
/// batch before the auto-merge entry behind it; the entries go back in
/// their order (the person's first), the person's lands, then the
/// auto-merge entry is judged alone on the new target and lands.
#[tokio::test]
async fn a_persons_stop_cuts_the_batch_before_the_auto_entry_in_order() {
    let mut w = world().await;
    let a_txt = lines(600, "a");
    w.rebase_main(&[("a.txt", &a_txt)]);
    let h = w.mr("fh", &[("h.txt", "x\n")]).await; // deletes a.txt: 600 lines
    let x = w.mr("fx", &[("a.txt", &a_txt), ("x.txt", "x\n")]).await;
    w.enqueue(&h).await.expect("h queued by dave");
    w.risk(&x, CheckConclusion::Success, "No risk found").await;
    w.auto().tick().await.expect("tick");
    assert!(w.live_entry(&x).await.is_some(), "x queued by auto-merge");
    let worker = w.worker("w1");
    let queue = w.queue_id().await;
    let built = worker.tick().await.expect("tick").expect("a step");
    assert_eq!(built.outcome, "built");
    w.finish_pipeline(queue, &BTreeSet::new()).await;
    let cut = worker.tick().await.expect("tick").expect("a step");
    assert_eq!(cut.outcome, "abandoned", "{cut:?}");
    let batch = qdb::batch(&w.t.db, cut.batch_id.expect("id"))
        .await
        .expect("read")
        .expect("batch");
    assert_eq!(batch.reason.as_deref(), Some("merge_result_cut"));
    let queued = qdb::entries(&w.t.db, queue, &[EntryState::Queued])
        .await
        .expect("entries");
    let order: Vec<i64> = queued.iter().map(|e| e.iid).collect();
    assert_eq!(order, vec![h.iid, x.iid], "the original order");
    let view = w
        .review
        .merge_queue(w.project, &branch("main"), 50)
        .await
        .expect("view");
    assert_eq!(view.queue.expect("queue").batch_limit, 1);
    let sizes = w.drive(&worker, &BTreeSet::new()).await;
    assert_eq!(
        sizes,
        vec![1, 1],
        "the person's alone, then the auto entry alone"
    );
    assert_eq!(w.state_of(&h).await, forge_core::MergeRequestState::Merged);
    assert_eq!(w.state_of(&x).await, forge_core::MergeRequestState::Merged);
    assert!(w.main_has("x.txt") && !w.main_has("a.txt"));
}

/// JSON log lines written on the installing thread while its guard lives.
/// One global subscriber writes to a thread-local sink (a thread-local
/// subscriber would let a callsite first hit by a parallel test stay
/// cached as "never": the pattern of forge-db `runner_stop_tests`).
#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

thread_local! {
    static SINK: std::cell::RefCell<Option<Captured>> = const { std::cell::RefCell::new(None) };
}

struct ThreadSink;

impl std::io::Write for ThreadSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        SINK.with(|s| {
            if let Some(c) = s.borrow().as_ref() {
                c.0.lock().expect("log buffer").extend_from_slice(buf);
            }
        });
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct CaptureGuard;

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        SINK.with(|s| s.borrow_mut().take());
    }
}

impl Captured {
    fn install(&self) -> CaptureGuard {
        static GLOBAL: std::sync::Once = std::sync::Once::new();
        GLOBAL.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .json()
                // Debug: the train lint's skip line (`queue_train_lint`).
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(|| ThreadSink)
                .finish();
            tracing::subscriber::set_global_default(subscriber)
                .expect("the only global subscriber");
        });
        SINK.with(|s| *s.borrow_mut() = Some(self.clone()));
        CaptureGuard
    }

    /// The captured events as JSON lines.
    fn lines(&self) -> Vec<serde_json::Value> {
        let bytes = self.0.lock().expect("log buffer").clone();
        String::from_utf8(bytes)
            .expect("utf-8 logs")
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("a JSON log line"))
            .collect()
    }

    /// The levels of the captured events named `event`, in order.
    fn levels(&self, event: &str) -> Vec<String> {
        self.lines()
            .iter()
            .filter(|e| e["fields"]["event"] == event)
            .map(|e| e["level"].as_str().unwrap_or("").to_owned())
            .collect()
    }

    /// The fields of the captured events named `event`.
    fn named(&self, event: &str) -> Vec<serde_json::Value> {
        self.lines()
            .iter()
            .filter(|e| e["fields"]["event"] == event)
            .map(|e| e["fields"].clone()) // clone: the fields outlive the line
            .collect()
    }
}

/// Plan 18 S0 (measure, no behavior change): the batch's two log lines
/// carry what its phases cost — the build on `batch_built`; the wait for
/// the merge lock, the landing under it and the train lint (plan 18 S1:
/// measured when one is injected — `queue_train_lint` — and 0 for this
/// worker without one) on `batch_landed`; each with the git processes the
/// phase started.
#[tokio::test]
async fn batch_landed_log_carries_phase_timings() {
    let mut w = world().await;
    let mrs = four(&mut w).await;
    let worker = w.worker("w1");
    let logs = Captured::default();
    let started = std::time::Instant::now();
    let sizes = {
        let _guard = logs.install();
        w.drive(&worker, &BTreeSet::new()).await
    };
    let wall_ms = u64::try_from(started.elapsed().as_millis()).expect("ms") + 1;
    assert_eq!(sizes, [4]);
    assert_outcome(&w, &mrs, &BTreeSet::new()).await;

    let built = logs.named("forge.merge_queue.batch_built");
    assert_eq!(built.len(), 1, "{built:?}");
    let built = &built[0];
    let build_ms = built["build_ms"].as_u64();
    assert!(
        build_ms.is_some_and(|ms| (1..=wall_ms).contains(&ms)),
        "build_ms within the run's {wall_ms} ms: {built}"
    );
    // Every member is merged onto the train by git.
    assert!(
        built["git_spawns"].as_u64().is_some_and(|n| n >= 4),
        "git_spawns of the build: {built}"
    );

    let landed = logs.named("forge.merge_queue.batch_landed");
    assert_eq!(landed.len(), 1, "{landed:?}");
    let landed = &landed[0];
    assert_eq!(landed["size"], 4, "{landed}");
    assert_eq!(
        landed["lint_ms"].as_u64(),
        Some(0),
        "no train lint injected: {landed}"
    );
    let lock_wait_ms = landed["lock_wait_ms"].as_u64();
    let land_ms = landed["land_ms"].as_u64();
    assert!(
        lock_wait_ms.is_some_and(|ms| ms <= wall_ms),
        "lock_wait_ms: {landed}"
    );
    assert!(
        land_ms.is_some_and(|ms| (1..=wall_ms).contains(&ms)),
        "land_ms within the run's {wall_ms} ms: {landed}"
    );
    // The landing moves the target with git (the compare-and-swap).
    assert!(
        landed["git_spawns"].as_u64().is_some_and(|n| n >= 1),
        "git_spawns of the landing: {landed}"
    );
    // The phases of one batch fit in the run that drove it.
    let phases = build_ms.unwrap_or(0) + lock_wait_ms.unwrap_or(0) + land_ms.unwrap_or(0);
    assert!(phases <= wall_ms, "{phases} ms of phases in {wall_ms} ms");
}
