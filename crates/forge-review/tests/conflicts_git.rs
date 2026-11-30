#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly (rust/testing.md)
//! The conflict scan (M3 X6, plan 04 C-2) against a real bare repository
//! and the development database. Merge requests are opened through
//! forge-review and their versions recorded by the version job
//! (`forge_review::refresh`), which also requests the scan; the scan then
//! runs `merge-base`, `diff-tree` and `merge-tree` with the real git:
//! the same lines changed on both sides are predicted (drafts included,
//! one event per side), disjoint paths never reach a trial merge, the same
//! file in other hunks is clean, a conflict with the target alone is not
//! the pair's, and the caps and timeouts make a scan `incomplete`.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use forge_core::{ProjectId, RepoId, RequestId, UserId};
use forge_db::repositories;
use forge_db::review::{
    conflict_predictions, conflict_scan, ConflictScanRequest, PairOutcome, RefreshRequest,
    ScanStatus,
};
use forge_db::test_support::FreshDb;
use forge_git::browse::{BrowseLimits, Browser};
use forge_git::mergeability::MergeTreeLimits;
use forge_git::{Git, GitConfig, StorageRoot};
use forge_review::{
    refresh, scan, ConflictPredictor, NewFields, Review, ScanLimits, StoredMergeRequest,
    VersionRefs,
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

/// Twenty numbered lines (the base content of `a.txt` and `b.txt`).
fn lines() -> Vec<String> {
    (1..=20).map(|n| format!("line {n}")).collect()
}

fn with_line(n: usize, text: &str) -> String {
    let mut l = lines();
    l[n - 1] = text.to_owned();
    l.join("\n") + "\n"
}

/// The tree of `files` (paths may hold one directory level: `d/x`).
fn tree_of(repo: &Path, files: &[(&str, String)]) -> String {
    let mut top: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    let mut dirs: std::collections::BTreeMap<String, Vec<(String, String)>> =
        std::collections::BTreeMap::new();
    for (name, content) in files {
        match name.split_once('/') {
            Some((dir, rest)) => dirs
                .entry(dir.to_owned())
                .or_default()
                .push((rest.to_owned(), content.clone())),
            None => {
                let blob = plumb(
                    repo,
                    &["hash-object", "-w", "--stdin"],
                    Some(content.as_bytes()),
                );
                top.insert((*name).to_owned(), format!("100644 blob {blob}"));
            }
        }
    }
    for (dir, entries) in dirs {
        let inner: Vec<(&str, String)> = entries
            .iter()
            .map(|(n, c)| (n.as_str(), c.clone()))
            .collect();
        let sub = tree_of(repo, &inner);
        top.insert(dir, format!("040000 tree {sub}"));
    }
    let mut listing = String::new();
    for (name, entry) in top {
        listing.push_str(&format!("{entry}\t{name}\n"));
    }
    plumb(repo, &["mktree"], Some(listing.as_bytes()))
}

/// A commit of `files` on top of `parent`.
fn commit(repo: &Path, parent: Option<&str>, files: &[(&str, String)]) -> String {
    let tree = tree_of(repo, files);
    let mut args = vec!["commit-tree", tree.as_str(), "-m", "synthetic"];
    if let Some(p) = parent {
        args.extend(["-p", p]);
    }
    plumb(repo, &args, None)
}

struct World {
    t: FreshDb,
    _home: tempfile::TempDir,
    _root: tempfile::TempDir,
    path: PathBuf,
    git: Git,
    storage: StorageRoot,
    owner: UserId,
    project: ProjectId,
    repo: RepoId,
    review: Review,
    refs: VersionRefs,
    /// The base files on `main`.
    base: Vec<(&'static str, String)>,
    base_commit: String,
}

async fn world() -> World {
    let t = FreshDb::migrated().await;
    let owner = forge_db::users::create(
        &t.db,
        &system("req-user-olga"),
        &forge_db::users::NewUser::human("olga", "olga", "olga@example.test"),
    )
    .await
    .expect("user")
    .user_id;
    let web = project(&t, owner, &[]).await;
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
    let base = vec![
        ("a.txt", lines().join("\n") + "\n"),
        ("b.txt", lines().join("\n") + "\n"),
    ];
    let base_commit = commit(&path, None, &base);
    plumb(
        &path,
        &["update-ref", "refs/heads/main", &base_commit],
        None,
    );
    let browser = Browser::new(git.clone(), storage.clone(), BrowseLimits::default());
    let refs = VersionRefs::new(git.clone(), storage.clone()).with_browser(browser.clone());
    let review = Review::new(t.db.clone(), Arc::new(browser)).with_version_refs(refs.clone());
    World {
        t,
        _home: home,
        _root: root,
        path,
        git,
        storage,
        owner,
        project: web.project_id,
        repo: web.repository_id,
        review,
        refs,
        base,
        base_commit,
    }
}

impl World {
    /// The base files with `changes` applied (a new file is added).
    fn files(&self, changes: &[(&'static str, String)]) -> Vec<(&'static str, String)> {
        let mut files = self.base.clone();
        for (name, content) in changes {
            match files.iter_mut().find(|(n, _)| n == name) {
                Some(f) => f.1.clone_from(content),
                None => files.push((name, content.clone())),
            }
        }
        files
    }

    /// The base files without `removed`, with `changes` applied.
    fn files_without(
        &self,
        removed: &[&str],
        changes: &[(&'static str, String)],
    ) -> Vec<(&'static str, String)> {
        let mut files = self.files(changes);
        files.retain(|(n, _)| !removed.contains(n));
        files
    }

    /// A merge request on a branch at `files` (on `parent`), with its first
    /// version; the scan the version job requested.
    async fn mr_at(
        &self,
        name: &str,
        parent: &str,
        files: &[(&'static str, String)],
    ) -> (StoredMergeRequest, Option<i64>) {
        let head = commit(&self.path, Some(parent), files);
        plumb(
            &self.path,
            &["update-ref", &format!("refs/heads/{name}"), &head],
            None,
        );
        let proof = open_proof(
            &self.t,
            &session(self.owner),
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
        let report = refresh(
            &self.t.db,
            &self.refs,
            RefreshRequest {
                merge_request: mr.id,
                pushed_by: None,
            },
            &RequestId::parse(&format!("req-v-{name}")).expect("id"),
        )
        .await
        .expect("version");
        (mr, report.scan_requested)
    }

    /// Branch `name` at one commit on `parent` with `changes`, then a merge
    /// request onto `main` (`draft` as given) and its first version; the
    /// scan the version job requested, if any.
    async fn mr(
        &self,
        name: &str,
        parent: &str,
        changes: &[(&'static str, String)],
        draft: bool,
    ) -> (StoredMergeRequest, Option<i64>) {
        let head = commit(&self.path, Some(parent), &self.files(changes));
        plumb(
            &self.path,
            &["update-ref", &format!("refs/heads/{name}"), &head],
            None,
        );
        let proof = open_proof(
            &self.t,
            &session(self.owner),
            self.project,
            (name, "main"),
            draft,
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
        let report = refresh(
            &self.t.db,
            &self.refs,
            RefreshRequest {
                merge_request: mr.id,
                pushed_by: None,
            },
            &RequestId::parse(&format!("req-v-{name}")).expect("id"),
        )
        .await
        .expect("version");
        assert_eq!(report.outcome, "added");
        (mr, report.scan_requested)
    }

    fn predictor(&self, limits: ScanLimits) -> ConflictPredictor {
        // clone: the predictor owns its handles
        ConflictPredictor::new(self.git.clone(), self.storage.clone()).with_limits(limits)
    }

    async fn run(
        &self,
        mr: &StoredMergeRequest,
        seq: Option<i64>,
        limits: ScanLimits,
    ) -> Result<forge_review::ScanReport, forge_errors::ForgeError> {
        scan(
            &self.t.db,
            &self.predictor(limits),
            ConflictScanRequest {
                merge_request: mr.id,
                scan_seq: seq.expect("the version job requested a scan"),
            },
            &RequestId::parse(&format!("req-scan-{}", mr.iid)).expect("id"),
        )
        .await
    }

    async fn pair(&self, a: &StoredMergeRequest, b: &StoredMergeRequest) -> (String, Vec<String>) {
        let lo = a.id.get().min(b.id.get());
        let hi = a.id.get().max(b.id.get());
        let rows = self
            .t
            .json_rows(&format!(
                "SELECT outcome, conflicts FROM forge.merge_request_conflict_pairs \
                 WHERE low_mr_id = {lo} AND high_mr_id = {hi}"
            ))
            .await;
        let row = rows.first().expect("pair row");
        let conflicts = row["conflicts"]
            .as_array()
            .expect("conflicts")
            .iter()
            .map(|c| c.as_str().expect("path").to_owned())
            .collect();
        (
            row["outcome"].as_str().expect("outcome").to_owned(),
            conflicts,
        )
    }

    async fn predicted_events(&self) -> Vec<(i64, serde_json::Value)> {
        self.t
            .json_rows(
                "SELECT aggregate_id, payload FROM forge.events \
                 WHERE event_type = 'merge_request.conflict_predicted' ORDER BY id",
            )
            .await
            .into_iter()
            .map(|r| {
                (
                    r["aggregate_id"].as_i64().expect("id"),
                    r["payload"].clone(),
                )
            })
            .collect()
    }
}

/// C-2: two merge requests (one a draft) changing the same line of the same
/// file are predicted to conflict; both sides get the event and read it.
#[tokio::test]
async fn the_same_lines_changed_on_two_merge_requests_are_predicted_to_conflict() {
    let w = world().await;
    let base = w.base_commit.clone();
    let (one, seq1) = w
        .mr("one", &base, &[("a.txt", with_line(2, "one"))], false)
        .await;
    // Alone on the target: scanned, nothing to predict.
    let report = w
        .run(&one, seq1, ScanLimits::default())
        .await
        .expect("scan");
    assert_eq!(report.status, Some(ScanStatus::Scanned));
    assert_eq!(report.pairs_tried, 0);
    let (two, seq2) = w
        .mr("two", &base, &[("a.txt", with_line(2, "two"))], true)
        .await;
    let report = w
        .run(&two, seq2, ScanLimits::default())
        .await
        .expect("scan");
    assert_eq!(report.status, Some(ScanStatus::Scanned));
    assert_eq!(report.pairs_tried, 1);
    assert_eq!(report.predicted, vec![one.id]);
    assert_eq!(
        w.pair(&one, &two).await,
        ("conflict".to_owned(), vec!["a.txt".to_owned()])
    );
    let events = w.predicted_events().await;
    let sides: Vec<i64> = events.iter().map(|e| e.0).collect();
    assert_eq!(sides, vec![two.id.get(), one.id.get()]);
    assert_eq!(events[0].1["other_iid"], one.iid);
    assert_eq!(events[1].1["other_iid"], two.iid);
    // The draft is predicted against too, and both read the prediction.
    for (me, other) in [(&one, &two), (&two, &one)] {
        let read = conflict_predictions(&w.t.db, me.id).await.expect("read");
        assert_eq!(read.len(), 1, "{read:?}");
        assert_eq!(read[0].other, other.id);
        assert_eq!(read[0].conflicts, ["a.txt"]);
    }
    let (scan_row, preds) = w.review.conflicts(two.id).await.expect("conflicts");
    assert_eq!(scan_row.expect("row").status, ScanStatus::Scanned);
    assert_eq!((preds.len(), preds[0].other_draft), (1, false));
    let (_, preds) = w.review.conflicts(one.id).await.expect("conflicts");
    assert!(preds[0].other_draft, "the draft is the other side");
    // The same head again: the version job does not ask for another scan.
    let again = refresh(
        &w.t.db,
        &w.refs,
        RefreshRequest {
            merge_request: two.id,
            pushed_by: None,
        },
        &RequestId::parse("req-v-two-again").expect("id"),
    )
    .await
    .expect("refresh");
    assert_eq!(again.scan_requested, None);
    w.t.drop_now().await;
}

/// Narrow first: merge requests changing different files are `no_overlap`
/// without a trial merge; the same file in hunks far apart is `clean`.
#[tokio::test]
async fn disjoint_paths_are_no_overlap_and_other_hunks_are_clean() {
    let w = world().await;
    let base = w.base_commit.clone();
    let (one, _) = w
        .mr("one", &base, &[("a.txt", with_line(1, "one"))], false)
        .await;
    let (two, _) = w
        .mr("two", &base, &[("c.txt", "new\n".to_owned())], false)
        .await;
    let (three, seq3) = w
        .mr("three", &base, &[("a.txt", with_line(20, "three"))], false)
        .await;
    let report = w
        .run(&three, seq3, ScanLimits::default())
        .await
        .expect("scan");
    assert_eq!(report.status, Some(ScanStatus::Scanned));
    assert_eq!(report.pairs_tried, 1, "only the pair sharing a.txt");
    assert!(report.predicted.is_empty());
    assert_eq!(w.pair(&three, &two).await.0, "no_overlap");
    assert_eq!(w.pair(&three, &one).await.0, "clean");
    assert!(w.predicted_events().await.is_empty());
    w.t.drop_now().await;
}

/// A conflict that comes from the target alone (one side is based on a
/// newer target that changed the line the other changes) is that side's
/// conflict with the target (C-1), not a conflict between the two.
#[tokio::test]
async fn a_conflict_with_the_target_alone_is_not_predicted_between_the_two() {
    let w = world().await;
    let base = w.base_commit.clone();
    let (one, _) = w
        .mr(
            "one",
            &base,
            &[
                ("a.txt", with_line(2, "one")),
                ("b.txt", with_line(1, "one")),
            ],
            false,
        )
        .await;
    // The target moves: line 2 changes on main.
    let moved = commit(
        &w.path,
        Some(&base),
        &w.files(&[("a.txt", with_line(2, "main"))]),
    );
    plumb(&w.path, &["update-ref", "refs/heads/main", &moved], None);
    // Two is based on the new target and changes b.txt only, elsewhere.
    let two_files = w.files(&[
        ("a.txt", with_line(2, "main")),
        ("b.txt", with_line(20, "two")),
    ]);
    let head = commit(&w.path, Some(&moved), &two_files);
    plumb(&w.path, &["update-ref", "refs/heads/two", &head], None);
    let proof = open_proof(&w.t, &session(w.owner), w.project, ("two", "main"), false)
        .await
        .expect("proof");
    let two = w
        .review
        .open(
            &request("req-open-two"),
            &proof,
            ready(w.repo),
            &NewFields {
                title: "Two".to_owned(),
                description: String::new(),
            },
        )
        .await
        .expect("open");
    let report = refresh(
        &w.t.db,
        &w.refs,
        RefreshRequest {
            merge_request: two.id,
            pushed_by: None,
        },
        &RequestId::parse("req-v-two").expect("id"),
    )
    .await
    .expect("version");
    let report = w
        .run(&two, report.scan_requested, ScanLimits::default())
        .await
        .expect("scan");
    assert_eq!(report.pairs_tried, 1, "both change b.txt");
    assert!(report.predicted.is_empty(), "{report:?}");
    assert_eq!(w.pair(&one, &two).await.0, "clean");
    w.t.drop_now().await;
}

/// Bounds: more candidates than `pairs_max` make the scan `incomplete
/// pairs_capped` (the pair tried still predicts); FG-REVIEW-0022 is the
/// code of the log line.
#[tokio::test]
async fn a_scan_with_more_candidates_than_the_cap_is_incomplete() {
    let w = world().await;
    let base = w.base_commit.clone();
    let (one, _) = w
        .mr("one", &base, &[("a.txt", with_line(2, "one"))], false)
        .await;
    let (two, _) = w
        .mr("two", &base, &[("a.txt", with_line(2, "two"))], false)
        .await;
    let (three, seq3) = w
        .mr("three", &base, &[("a.txt", with_line(2, "three"))], false)
        .await;
    let limits = ScanLimits {
        pairs_max: 1,
        ..ScanLimits::default()
    };
    let report = w.run(&three, seq3, limits).await.expect("scan");
    assert_eq!(
        (report.status, report.reason),
        (Some(ScanStatus::Incomplete), Some("pairs_capped"))
    );
    assert_eq!((report.pairs_tried, report.pairs_skipped), (1, 1));
    assert_eq!(report.predicted.len(), 1);
    let row = conflict_scan(&w.t.db, three.id)
        .await
        .expect("read")
        .expect("row");
    assert_eq!(
        (row.status, row.reason.as_deref(), row.pairs_skipped),
        (ScanStatus::Incomplete, Some("pairs_capped"), 1)
    );
    // peers_max below the number of peers: incomplete peers_capped.
    let (four, seq4) = w
        .mr("four", &base, &[("c.txt", "four\n".to_owned())], false)
        .await;
    let limits = ScanLimits {
        peers_max: 1,
        ..ScanLimits::default()
    };
    let report = w.run(&four, seq4, limits).await.expect("scan");
    assert_eq!(report.reason, Some("peers_capped"));
    let _ = (one, two);
    w.t.drop_now().await;
}

/// A git timeout on a pair is stored on the pair (`failed git_timeout`) and
/// the scan is `incomplete pair_failed` — never "no conflict". It is not
/// the job's failure (review MEDIUM: only a failure on the scanned merge
/// request itself retries the job; the sweep re-requests the scan).
#[tokio::test]
async fn a_git_timeout_on_a_pair_is_stored_on_the_pair() {
    let w = world().await;
    let base = w.base_commit.clone();
    let (one, _) = w
        .mr("one", &base, &[("a.txt", with_line(2, "one"))], false)
        .await;
    let (two, seq2) = w
        .mr("two", &base, &[("a.txt", with_line(2, "two"))], false)
        .await;
    // A git that never answers `merge-tree`: the timeout is certain (a
    // near-zero timeout is not: a fast git can win the race).
    let fake = tempfile::tempdir().expect("fake git dir");
    let stalled = forge_git::test_git::stalled_git(w._home.path(), fake.path(), Some("merge-tree"));
    let limits = ScanLimits {
        merge_tree: MergeTreeLimits {
            timeout: forge_git::test_git::STALL,
            ..MergeTreeLimits::default()
        },
        ..ScanLimits::default()
    };
    let report = scan(
        &w.t.db,
        &ConflictPredictor::new(stalled, w.storage.clone()).with_limits(limits),
        ConflictScanRequest {
            merge_request: two.id,
            scan_seq: seq2.expect("the version job requested a scan"),
        },
        &RequestId::parse("req-scan-stalled").expect("id"),
    )
    .await
    .expect("a pair failure is stored");
    assert_eq!(report.reason, Some("pair_failed"));
    let row = conflict_scan(&w.t.db, two.id)
        .await
        .expect("read")
        .expect("row");
    assert_eq!(
        (row.status, row.reason.as_deref()),
        (ScanStatus::Incomplete, Some("pair_failed"))
    );
    let lo = one.id.get().min(two.id.get());
    let rows =
        w.t.json_rows(&format!(
            "SELECT outcome, reason FROM forge.merge_request_conflict_pairs WHERE low_mr_id = {lo}"
        ))
        .await;
    let outcome = rows[0]["outcome"].as_str().expect("outcome").to_owned();
    assert_eq!(
        (outcome.as_str(), rows[0]["reason"].as_str()),
        ("failed", Some("git_timeout"))
    );
    assert_eq!(
        PairOutcome::parse(&outcome),
        Some(PairOutcome::Failed),
        "a failed pair is shown, never as no conflict"
    );
    w.t.drop_now().await;
}

/// Review HIGH (git-protocol): a rename on one side and an edit of the same
/// lines on the other conflict at the rename's destination, which only one
/// side's `--no-renames` path set holds. Never downgraded to clean.
#[tokio::test]
async fn a_rename_with_an_edit_against_an_edit_is_predicted() {
    let w = world().await;
    let base = w.base_commit.clone();
    let (one, _) = w
        .mr_at(
            "one",
            &base,
            &w.files_without(&["a.txt"], &[("moved.txt", with_line(2, "one"))]),
        )
        .await;
    let (two, seq) = w
        .mr_at("two", &base, &w.files(&[("a.txt", with_line(2, "two"))]))
        .await;
    let report = w.run(&two, seq, ScanLimits::default()).await.expect("scan");
    assert_eq!(report.predicted, vec![one.id], "{report:?}");
    assert_eq!(w.pair(&one, &two).await.0, "conflict");
    w.t.drop_now().await;
}

/// Review HIGH: the same file renamed to two different names conflicts
/// (rename/rename), though each destination is in one side's set only.
#[tokio::test]
async fn a_rename_to_two_names_is_predicted() {
    let w = world().await;
    let base = w.base_commit.clone();
    let a = lines().join("\n") + "\n";
    let (one, _) = w
        .mr_at(
            "one",
            &base,
            &w.files_without(&["a.txt"], &[("one.txt", a.clone())]),
        )
        .await;
    let (two, seq) = w
        .mr_at(
            "two",
            &base,
            &w.files_without(&["a.txt"], &[("two.txt", a)]),
        )
        .await;
    let report = w.run(&two, seq, ScanLimits::default()).await.expect("scan");
    assert_eq!(report.predicted, vec![one.id], "{report:?}");
    w.t.drop_now().await;
}

/// Review HIGH: a file on one side where the other adds a directory of the
/// same name (directory/file) shares no exact path, yet conflicts: the
/// narrowing counts a path and its directory as overlapping.
#[tokio::test]
async fn a_file_against_a_directory_of_the_same_name_is_predicted() {
    let w = world().await;
    let base = w.base_commit.clone();
    let (one, _) = w
        .mr_at("one", &base, &w.files(&[("d", "a file\n".to_owned())]))
        .await;
    let (two, seq) = w
        .mr_at(
            "two",
            &base,
            &w.files(&[("d/x", "in a directory\n".to_owned())]),
        )
        .await;
    let report = w.run(&two, seq, ScanLimits::default()).await.expect("scan");
    assert_eq!(report.pairs_tried, 1, "not narrowed away: {report:?}");
    assert_eq!(report.predicted, vec![one.id], "{report:?}");
    w.t.drop_now().await;
}

/// Review MEDIUM: with no budget left, no git process is started with a
/// zero timeout (the budget is checked in Rust before any spawn, so the
/// zero budget is deterministic): the candidate is skipped as `budget_exhausted`.
#[tokio::test]
async fn an_exhausted_budget_skips_the_pair_without_running_git() {
    let w = world().await;
    let base = w.base_commit.clone();
    let (_one, _) = w
        .mr("one", &base, &[("a.txt", with_line(2, "one"))], false)
        .await;
    let (two, seq) = w
        .mr("two", &base, &[("a.txt", with_line(2, "two"))], false)
        .await;
    let limits = ScanLimits {
        budget: Duration::ZERO,
        ..ScanLimits::default()
    };
    let report = w.run(&two, seq, limits).await.expect("stored");
    assert_eq!(
        (report.status, report.reason),
        (Some(ScanStatus::Failed), Some("budget_exhausted")),
        "{report:?}"
    );
    assert_eq!(report.pairs_tried, 0);
    w.t.drop_now().await;
}

/// Review HIGH: a failed scan request never fails the version job (the
/// version is recorded, `scan_requested` is `None`), and the sweep requests
/// the scan the version job could not (`never_scanned`).
#[tokio::test]
async fn a_failed_scan_request_does_not_fail_the_version_job() {
    let w = world().await;
    let base = w.base_commit.clone();
    // The scan table unreachable for the request (synthetic fault).
    w.t.exec_superuser(
        "ALTER TABLE forge.merge_request_conflict_scans RENAME TO merge_request_conflict_scans_away",
    )
    .await;
    let (one, seq) = w
        .mr("one", &base, &[("a.txt", with_line(2, "one"))], false)
        .await;
    assert_eq!(seq, None, "no scan was requested");
    w.t.exec_superuser(
        "ALTER TABLE forge.merge_request_conflict_scans_away RENAME TO merge_request_conflict_scans",
    )
    .await;
    let swept =
        forge_db::review::sweep_scans(&w.t.db, 10, &RequestId::parse("req-sw").expect("id"))
            .await
            .expect("sweep");
    assert_eq!(swept.len(), 1);
    assert_eq!(
        (swept[0].merge_request, swept[0].why.as_str()),
        (one.id, "never_scanned")
    );
    let report = w
        .run(&one, Some(swept[0].scan_seq), ScanLimits::default())
        .await
        .expect("scan");
    assert_eq!(report.status, Some(ScanStatus::Scanned));
    w.t.drop_now().await;
}

/// Re-review MEDIUM: a directory renamed on one side (`d/` → `e/`) and a file
/// added under the old directory on the other share no changed path, yet
/// merge-ort (directory renames = conflict, git 2.38+ `merge-tree`) reports
/// a conflict at the suggested new place (`e/new`, exit 1 — checked with git
/// 2.53). The narrowing keeps the pair: the deleted path's directory is a
/// directory of a path on the other side.
#[tokio::test]
async fn a_directory_rename_against_a_file_added_in_it_is_predicted() {
    let w = world().await;
    let base = commit(
        &w.path,
        Some(&w.base_commit),
        &w.files(&[("d/x", "x\n".to_owned()), ("d/y", "y\n".to_owned())]),
    );
    plumb(&w.path, &["update-ref", "refs/heads/main", &base], None);
    let renamed = w.files(&[("e/x", "x\n".to_owned()), ("e/y", "y\n".to_owned())]);
    let (one, _) = w.mr_at("one", &base, &renamed).await;
    let added = w.files(&[
        ("d/x", "x\n".to_owned()),
        ("d/y", "y\n".to_owned()),
        ("d/new", "n\n".to_owned()),
    ]);
    let (two, seq) = w.mr_at("two", &base, &added).await;
    let report = w.run(&two, seq, ScanLimits::default()).await.expect("scan");
    assert_eq!(report.pairs_tried, 1, "not narrowed away: {report:?}");
    assert_eq!(report.predicted, vec![one.id], "{report:?}");
    assert_eq!(
        w.pair(&one, &two).await,
        ("conflict".to_owned(), vec!["e/new".to_owned()])
    );
    w.t.drop_now().await;
}

/// ADR-0037 Amendment 2026-11-30 h: one predictor (the worker's) keeps the
/// side reads it made. The first scan reads its own side and its peer's;
/// the second, on the same tip, finds both kept (its own side was the first
/// scan's peer) and starts only the tip's read — with the answer a fresh
/// predictor finds.
#[tokio::test]
async fn a_side_read_on_the_same_tip_is_not_made_again() {
    let w = world().await;
    let base = w.base_commit.clone();
    let (one, seq1) = w
        .mr("one", &base, &[("a.txt", with_line(1, "one"))], false)
        .await;
    let (two, seq2) = w
        .mr("two", &base, &[("c.txt", "new\n".to_owned())], false)
        .await;
    let shared = w.predictor(ScanLimits::default());
    let run = |mr: &StoredMergeRequest, seq: Option<i64>| {
        let request = ConflictScanRequest {
            merge_request: mr.id,
            scan_seq: seq.expect("the version job requested a scan"),
        };
        let id = RequestId::parse(&format!("req-scan-shared-{}", mr.iid)).expect("id");
        let (db, predictor) = (w.t.db.clone(), shared.clone()); // clone: the scan owns its handles
        async move {
            forge_git::counting_spawns(async move {
                let report = scan(&db, &predictor, request, &id).await;
                (report, forge_git::scoped_git_spawns())
            })
            .await
        }
    };
    let (first, first_spawns) = run(&one, seq1).await;
    let first = first.expect("scan one");
    assert_eq!(first.status, Some(ScanStatus::Scanned));
    let (second, second_spawns) = run(&two, seq2).await;
    let second = second.expect("scan two");
    assert_eq!(second.status, Some(ScanStatus::Scanned));
    assert_eq!(second.pairs_tried, 0, "disjoint paths: {second:?}");
    assert!(
        first_spawns > 1,
        "the first scan read both sides: {first_spawns}"
    );
    assert_eq!(second_spawns, 1, "only the target tip was read again");
    assert_eq!(w.pair(&two, &one).await.0, "no_overlap");
    w.t.drop_now().await;
}

/// ADR-0037 Amendment 2026-11-30 k: with a browser, the scan's path diffs
/// are built from the tree objects through its long-lived `cat-file`
/// (git's `--raw` bytes, kept for the pair): the same scan and pair
/// answers as reading git, with fewer git processes.
#[tokio::test]
async fn the_side_diffs_built_through_a_browser_are_the_same_answer() {
    let mut answers = Vec::new();
    let mut counts = Vec::new();
    for with_browser in [false, true] {
        let w = world().await;
        let base = w.base_commit.clone();
        let (one, _) = w
            .mr("one", &base, &[("a.txt", with_line(1, "one"))], false)
            .await;
        let (two, seq2) = w
            .mr("two", &base, &[("a.txt", with_line(1, "two"))], false)
            .await;
        let mut predictor = w.predictor(ScanLimits::default());
        if with_browser {
            let b = Browser::new(w.git.clone(), w.storage.clone(), BrowseLimits::default());
            let at = forge_core::ObjectId::parse(&base).expect("oid");
            // Starts the long-lived process (once; the same commit: empty).
            assert!(
                b.prime_raw_diff(&w.git, w.repo, (&at, &at), Duration::from_secs(20))
                    .await
            );
            predictor = predictor.with_browser(b);
        }
        let request = ConflictScanRequest {
            merge_request: two.id,
            scan_seq: seq2.expect("the version job requested a scan"),
        };
        let id = RequestId::parse("req-scan-browser").expect("id");
        let (report, spawns) = forge_git::counting_spawns(async {
            let report = scan(&w.t.db, &predictor, request, &id).await;
            (report, forge_git::scoped_git_spawns())
        })
        .await;
        let report = report.expect("scan");
        assert_eq!(report.status, Some(ScanStatus::Scanned));
        answers.push((report.pairs_tried, w.pair(&two, &one).await));
        counts.push(spawns);
        w.t.drop_now().await;
    }
    assert_eq!(answers[0], answers[1], "the same answers");
    assert_eq!(answers[1].1 .0, "conflict", "{answers:?}");
    assert!(counts[1] < counts[0], "fewer git processes: {counts:?}");
}
