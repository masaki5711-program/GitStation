#![allow(clippy::expect_used, clippy::unwrap_used)] // tests may fail loudly

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use forge_core::{ObjectId, RepoId};
use forge_errors::ErrorCode;

use super::*;
use crate::test_git::{stalled_git, STALL};
use crate::GitConfig;

#[path = "mergeability_path_rule_tests.rs"]
mod path_rule;

const T: Duration = Duration::from_secs(20);

struct Fixture {
    home: tempfile::TempDir,
    _root_dir: tempfile::TempDir,
    git: Git,
    root: StorageRoot,
    id: RepoId,
    path: PathBuf,
}

async fn fixture() -> Fixture {
    let home = tempfile::tempdir().expect("home");
    let root_dir = tempfile::tempdir().expect("root");
    let git = Git::new(GitConfig::new("git", home.path()));
    let root = StorageRoot::open(root_dir.path()).expect("root");
    let id = RepoId::new(9);
    let path = root
        .init_bare(&git, id, uuid::Uuid::new_v4(), None)
        .await
        .expect("init");
    Fixture {
        home,
        _root_dir: root_dir,
        git,
        root,
        id,
        path,
    }
}

/// Plumbing on the bare repository (test setup only; synthetic content).
fn plumb(repo: &Path, args: &[&str], input: Option<&str>) -> String {
    use std::io::Write as _;
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "forge-test")
        .env("GIT_AUTHOR_EMAIL", "forge-test@example.invalid")
        .env("GIT_COMMITTER_NAME", "forge-test")
        .env("GIT_COMMITTER_EMAIL", "forge-test@example.invalid")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("git");
    let mut stdin = child.stdin.take().expect("stdin");
    if let Some(input) = input {
        stdin.write_all(input.as_bytes()).expect("write");
    }
    drop(stdin);
    let out = child.wait_with_output().expect("wait");
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

/// A commit whose tree holds `files` (flat names) on top of `parents`.
fn commit(repo: &Path, files: &[(&str, &str)], parents: &[&ObjectId]) -> ObjectId {
    let mut listing = String::new();
    let mut sorted: Vec<&(&str, &str)> = files.iter().collect();
    sorted.sort_by_key(|(name, _)| *name);
    for (name, content) in sorted {
        let blob = plumb(repo, &["hash-object", "-w", "--stdin"], Some(content));
        listing.push_str(&format!("100644 blob {blob}\t{name}\n"));
    }
    let tree = plumb(repo, &["mktree"], Some(&listing));
    let mut args = vec![
        "commit-tree".to_owned(),
        tree,
        "-m".into(),
        "synthetic".into(),
    ];
    for p in parents {
        args.push("-p".into());
        args.push(p.as_str().to_owned());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    ObjectId::parse(&plumb(repo, &args, None)).expect("oid")
}

/// A base, a target that changed `README` and a head that changed it
/// differently (conflict), and a head that only added a file (clean).
struct Histories {
    base: ObjectId,
    target: ObjectId,
    conflicting: ObjectId,
    clean: ObjectId,
}

fn histories(repo: &Path) -> Histories {
    let base = commit(repo, &[("README", "base\n"), ("other", "o\n")], &[]);
    let target = commit(repo, &[("README", "target\n"), ("other", "o\n")], &[&base]);
    let conflicting = commit(repo, &[("README", "head\n"), ("other", "o\n")], &[&base]);
    let clean = commit(
        repo,
        &[("README", "base\n"), ("other", "o\n"), ("added", "a\n")],
        &[&base],
    );
    Histories {
        base,
        target,
        conflicting,
        clean,
    }
}

impl Fixture {
    async fn trial(
        &self,
        target: &ObjectId,
        head: &ObjectId,
        limits: MergeTreeLimits,
    ) -> Result<MergeTree, ForgeError> {
        self.git
            .merge_tree(&self.root, self.id, target, head, limits)
            .await
    }
}

/// ADR-0024 §3: the argument vector and the exit codes of every case the
/// mergeability job relies on. Run against the local git (2.53 on the
/// maintainer's PC); git 2.38 itself — the minimum — is not available
/// here, so the "2.38" in the name is the contract, verified on newer git
/// only (the options used all exist since 2.38: `--write-tree`,
/// `--name-only`, `-z`; `merge-base --is-ancestor` is older).
#[tokio::test]
async fn merge_tree_exit_codes_on_git_2_38() {
    let f = fixture().await;
    let h = histories(&f.path);
    let argv: Vec<String> = f
        .git
        .merge_tree_command(&f.path, &h.target, &h.conflicting)
        .expect("command")
        .argv()
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        argv,
        [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            "--end-of-options",
            h.target.as_str(),
            h.conflicting.as_str(),
        ]
    );
    // Exit 0: one tree id.
    let clean = f
        .trial(&h.target, &h.clean, MergeTreeLimits::default())
        .await
        .expect("clean");
    assert!(matches!(clean, MergeTree::Clean { .. }), "{clean:?}");
    // Exit 1: the conflicted path, no messages in the list.
    let conflict = f
        .trial(&h.target, &h.conflicting, MergeTreeLimits::default())
        .await
        .expect("conflict");
    assert_eq!(
        conflict,
        MergeTree::Conflicted {
            files: vec!["README".to_owned()],
            files_truncated: false,
        }
    );
    // merge-base: exit 0 with the id; --is-ancestor: exit 0 / 1.
    let base = f
        .git
        .merge_base(&f.root, f.id, &h.target, &h.conflicting, T)
        .await
        .expect("merge-base");
    assert_eq!(base, Some(h.base.clone()));
    assert!(f
        .git
        .is_ancestor(&f.root, f.id, &h.base, &h.target, T)
        .await
        .expect("ancestor"));
    assert!(!f
        .git
        .is_ancestor(&f.root, f.id, &h.target, &h.conflicting, T)
        .await
        .expect("not an ancestor"));
}

/// A clean merge prints one id: it fits even the smallest cap, so the
/// overflow rule never turns a clean merge into a conflict.
#[tokio::test]
async fn a_clean_merge_fits_the_smallest_cap() {
    let f = fixture().await;
    let h = histories(&f.path);
    let limits = MergeTreeLimits {
        max_output_bytes: 80,
        ..MergeTreeLimits::default()
    };
    let clean = f.trial(&h.target, &h.clean, limits).await.expect("clean");
    assert!(matches!(clean, MergeTree::Clean { .. }), "{clean:?}");
}

/// ADR-0024 §3 (re-review): an output over the cap stops git before its
/// exit code is known; that is a conflict with a cut list, never
/// FG-GIT-0006, and no half-read name is listed.
#[tokio::test]
async fn an_overflowing_conflict_list_is_a_conflict_with_files_truncated() {
    let f = fixture().await;
    let names: Vec<String> = (0..40)
        .map(|n| format!("conflicting-file-with-a-long-name-{n:04}"))
        .collect();
    let with = |content: &'static str| -> Vec<(&str, &str)> {
        names.iter().map(|n| (n.as_str(), content)).collect()
    };
    let base = commit(
        &f.path,
        &with(
            "base
",
        ),
        &[],
    );
    let target = commit(
        &f.path,
        &with(
            "target
",
        ),
        &[&base],
    );
    let head = commit(
        &f.path,
        &with(
            "head
",
        ),
        &[&base],
    );
    let limits = MergeTreeLimits {
        max_output_bytes: 512,
        ..MergeTreeLimits::default()
    };
    let got = f.trial(&target, &head, limits).await.expect("overflow");
    let MergeTree::Conflicted {
        files,
        files_truncated,
    } = got
    else {
        panic!("an overflow must be a conflict: {got:?}");
    };
    assert!(files_truncated);
    assert!(!files.is_empty());
    for file in &files {
        assert!(names.contains(file), "a half-read name was listed: {file}");
    }
}

#[tokio::test]
async fn more_conflicts_than_max_files_are_cut_and_marked() {
    let f = fixture().await;
    let names = ["a", "b", "c", "d", "e"];
    let with = |content: &'static str| -> Vec<(&str, &str)> {
        names.iter().map(|n| (*n, content)).collect()
    };
    let base = commit(&f.path, &with("base\n"), &[]);
    let target = commit(&f.path, &with("target\n"), &[&base]);
    let head = commit(&f.path, &with("head\n"), &[&base]);
    let limits = MergeTreeLimits {
        max_files: 2,
        ..MergeTreeLimits::default()
    };
    let got = f.trial(&target, &head, limits).await.expect("conflict");
    assert_eq!(
        got,
        MergeTree::Conflicted {
            files: vec!["a".to_owned(), "b".to_owned()],
            files_truncated: true,
        }
    );
}

/// Unrelated histories are never "clean": merge-tree refuses them (exit
/// 128, FG-GIT-0003) and merge-base has no answer (exit 1, `None`).
#[tokio::test]
async fn unrelated_histories_are_an_error_not_a_clean_merge() {
    let f = fixture().await;
    let h = histories(&f.path);
    let orphan = commit(&f.path, &[("elsewhere", "x\n")], &[]);
    let err = f
        .trial(&h.target, &orphan, MergeTreeLimits::default())
        .await
        .expect_err("unrelated");
    assert_eq!(err.code(), ErrorCode::GitProcessFailed, "{err}");
    let base = f
        .git
        .merge_base(&f.root, f.id, &h.target, &orphan, T)
        .await
        .expect("merge-base");
    assert_eq!(base, None);
}

/// Plan 18 S4 (review): `merge-base --all` in one call — the best base
/// first (the one `merge-base` answers), and whether there are others. A
/// criss-cross history has two; unrelated histories none; the time limit
/// and a missing object are failures, never "one base".
#[tokio::test]
async fn merge_bases_tell_a_criss_cross_history_from_a_single_base() {
    let f = fixture().await;
    let h = histories(&f.path);
    let one = f
        .git
        .merge_bases(&f.root, f.id, &h.target, &h.clean, T)
        .await
        .expect("merge-base");
    assert_eq!(
        one,
        MergeBases {
            best: Some(h.base.clone()),
            several: false,
        }
    );
    // x and y fork from the base; each side then merges the other: the
    // two merges have x and y as merge bases.
    let x = commit(&f.path, &[("README", "base\n"), ("x", "x\n")], &[&h.base]);
    let y = commit(&f.path, &[("README", "base\n"), ("y", "y\n")], &[&h.base]);
    let both = [("README", "base\n"), ("x", "x\n"), ("y", "y\n")];
    let left = commit(&f.path, &both, &[&x, &y]);
    let right = commit(&f.path, &both, &[&y, &x]);
    let crossed = f
        .git
        .merge_bases(&f.root, f.id, &left, &right, T)
        .await
        .expect("merge-base");
    assert!(crossed.several, "{crossed:?}");
    let best = f
        .git
        .merge_base(&f.root, f.id, &left, &right, T)
        .await
        .expect("merge-base");
    assert!(best == Some(x) || best == Some(y), "{best:?}");
    assert_eq!(crossed.best, best, "the best base is the first listed");

    let orphan = commit(&f.path, &[("elsewhere", "x\n")], &[]);
    let none = f
        .git
        .merge_bases(&f.root, f.id, &h.target, &orphan, T)
        .await
        .expect("merge-base");
    assert_eq!(
        none,
        MergeBases {
            best: None,
            several: false,
        }
    );

    let missing = ObjectId::parse(&"e".repeat(40)).expect("oid");
    let err = f
        .git
        .merge_bases(&f.root, f.id, &h.target, &missing, T)
        .await
        .expect_err("missing");
    assert_eq!(err.code(), ErrorCode::GitProcessFailed, "{err}");
    let tmp = tempfile::tempdir().expect("tmp");
    let err = stalled_git(f.home.path(), tmp.path(), None)
        .merge_bases(&f.root, f.id, &h.target, &h.clean, STALL)
        .await
        .expect_err("timeout");
    assert_eq!(err.code(), ErrorCode::GitTimeout, "{err}");
}

/// A list cut at the cap is "several" with the bases read whole; a cut
/// before the first id ended, or anything that is not an id, is
/// unexpected output.
#[test]
fn a_cut_list_of_merge_bases_is_several() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let whole = merge_bases_of(format!("{a}\n").as_bytes(), false).expect("one");
    assert_eq!(whole.best, Some(ObjectId::parse(&a).expect("oid")));
    assert!(!whole.several);
    let two = merge_bases_of(format!("{a}\n{b}\n").as_bytes(), false).expect("two");
    assert!(two.several);
    let cut = merge_bases_of(format!("{a}\n{}", &b[..7]).as_bytes(), true).expect("cut");
    assert_eq!(cut.best, Some(ObjectId::parse(&a).expect("oid")));
    assert!(cut.several);
    for (out, cut) in [(&a[..7], true), ("", false), ("not an id\n", false)] {
        let err = merge_bases_of(out.as_bytes(), cut).expect_err("unexpected");
        assert_eq!(err.code(), ErrorCode::GitProcessFailed);
    }
    let err = merge_bases_of(format!("{a}\nnot an id\n").as_bytes(), false).expect_err("bad");
    assert_eq!(err.code(), ErrorCode::GitProcessFailed);
}

#[tokio::test]
async fn a_trial_merge_past_its_time_limit_is_git_timeout() {
    let f = fixture().await;
    let h = histories(&f.path);
    let limits = MergeTreeLimits {
        timeout: STALL,
        ..MergeTreeLimits::default()
    };
    let tmp = tempfile::tempdir().expect("tmp");
    let err = stalled_git(f.home.path(), tmp.path(), None)
        .merge_tree(&f.root, f.id, &h.target, &h.conflicting, limits)
        .await
        .expect_err("timeout");
    assert_eq!(err.code(), ErrorCode::GitTimeout, "{err}");
}

#[test]
fn a_cut_list_drops_the_name_git_was_writing() {
    let tree = "a".repeat(40);
    let out = format!("{tree}\0one\0two\0thr");
    let got = conflicted_files(out.as_bytes(), true, 100).expect("cut");
    assert_eq!(
        got,
        MergeTree::Conflicted {
            files: vec!["one".to_owned(), "two".to_owned()],
            files_truncated: true,
        }
    );
}

#[test]
fn an_exit_one_without_the_end_of_list_is_unexpected_output() {
    let tree = "a".repeat(40);
    let out = format!("{tree}\0one\0");
    let err = conflicted_files(out.as_bytes(), false, 100).expect_err("no end");
    assert_eq!(err.code(), ErrorCode::GitProcessFailed);
}

/// Review (LOW): an output cut in git's messages, after the list ended, is
/// a conflict whose list is complete.
#[test]
fn a_cut_after_the_end_of_the_list_keeps_the_list_whole() {
    let tree = "a".repeat(40);
    let out = format!("{tree}\0one\0two\0\0messages that were cu");
    let got = conflicted_files(out.as_bytes(), true, 100).expect("cut");
    assert_eq!(
        got,
        MergeTree::Conflicted {
            files: vec!["one".to_owned(), "two".to_owned()],
            files_truncated: false,
        }
    );
}

/// `merge-base` and `merge-base --is-ancestor` keep their time limit
/// (FG-GIT-0002) and fail on an object the repository does not have
/// (FG-GIT-0003) — never `None` / `false`.
#[tokio::test]
async fn merge_base_questions_time_out_and_refuse_missing_objects() {
    let f = fixture().await;
    let h = histories(&f.path);
    let missing = ObjectId::parse(&"e".repeat(40)).expect("oid");
    let tmp = tempfile::tempdir().expect("tmp");
    let stalled = stalled_git(f.home.path(), tmp.path(), None);
    let err = stalled
        .merge_base(&f.root, f.id, &h.target, &h.clean, STALL)
        .await
        .expect_err("timeout");
    assert_eq!(err.code(), ErrorCode::GitTimeout, "{err}");
    let err = stalled
        .is_ancestor(&f.root, f.id, &h.base, &h.target, STALL)
        .await
        .expect_err("timeout");
    assert_eq!(err.code(), ErrorCode::GitTimeout, "{err}");
    let err = f
        .git
        .merge_base(&f.root, f.id, &h.target, &missing, T)
        .await
        .expect_err("missing");
    assert_eq!(err.code(), ErrorCode::GitProcessFailed, "{err}");
    let err = f
        .git
        .is_ancestor(&f.root, f.id, &missing, &h.target, T)
        .await
        .expect_err("missing");
    assert_eq!(err.code(), ErrorCode::GitProcessFailed, "{err}");
    let err = f
        .trial(&h.target, &missing, MergeTreeLimits::default())
        .await
        .expect_err("missing");
    assert_eq!(err.code(), ErrorCode::GitProcessFailed, "{err}");
}

/// Merge load test 2026-11-29 §11 (ADR-0037 Amendment 2026-11-29 c): a
/// version's prepare asked git for the same merge base four times (the
/// version's bases, the mergeability check, risk, the conflict scan). Two
/// commit ids name their whole history, so the answer never changes: git
/// is asked once per (repository, a, b) on a handle and its clones, both
/// for `merge_base` and `merge_bases`. The other order and another pair
/// are their own questions; a failure is never remembered; a new handle
/// asks again.
#[tokio::test]
async fn a_merge_base_is_asked_of_git_once_per_pair() {
    let f = fixture().await;
    let h = histories(&f.path);
    let (first, again, bases, spawns) = crate::counting_spawns(async {
        let first = f
            .git
            .merge_base(&f.root, f.id, &h.target, &h.clean, T)
            .await;
        let again = f
            .git
            .clone() // clone: a clone shares what its handle knows
            .merge_base(&f.root, f.id, &h.target, &h.clean, T)
            .await;
        let bases = f
            .git
            .merge_bases(&f.root, f.id, &h.target, &h.clean, T)
            .await;
        (first, again, bases, crate::scoped_git_spawns())
    })
    .await;
    let first = first.expect("merge-base");
    assert_eq!(first, Some(h.base.clone()));
    assert_eq!(again.expect("merge-base"), first);
    assert_eq!(
        bases.expect("merge-base"),
        MergeBases {
            best: first.clone(),
            several: false,
        }
    );
    assert_eq!(spawns, 1, "one git process for the pair");

    let (other_order, other_pair, spawns) = crate::counting_spawns(async {
        let o = f
            .git
            .merge_base(&f.root, f.id, &h.clean, &h.target, T)
            .await;
        let p = f
            .git
            .merge_bases(&f.root, f.id, &h.target, &h.conflicting, T)
            .await;
        (o, p, crate::scoped_git_spawns())
    })
    .await;
    assert_eq!(other_order.expect("merge-base"), first);
    assert_eq!(other_pair.expect("merge-base").best, first);
    assert_eq!(spawns, 2, "their own questions");

    let missing = ObjectId::parse(&"e".repeat(40)).expect("oid");
    let spawns = crate::counting_spawns(async {
        for _ in 0..2 {
            let err = f
                .git
                .merge_base(&f.root, f.id, &h.target, &missing, T)
                .await
                .expect_err("missing");
            assert_eq!(err.code(), ErrorCode::GitProcessFailed, "{err}");
        }
        crate::scoped_git_spawns()
    })
    .await;
    assert_eq!(spawns, 2, "a failure is asked again");

    let fresh = Git::new(GitConfig::new("git", f.home.path()));
    let spawns = crate::counting_spawns(async {
        let best = fresh
            .merge_base(&f.root, f.id, &h.target, &h.clean, T)
            .await;
        assert_eq!(best.expect("merge-base"), first);
        crate::scoped_git_spawns()
    })
    .await;
    assert_eq!(spawns, 1, "a new handle asks git");
}
