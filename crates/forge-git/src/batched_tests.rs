#![allow(clippy::expect_used, clippy::unwrap_used)] // tests may fail loudly

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use forge_core::{ObjectId, RefName, RepoId};

use super::*;
use crate::{CommitQuery, GitConfig};

const T: Duration = Duration::from_secs(20);

/// `work`'s output and the git processes it started (this task only).
async fn counted<F: std::future::Future>(work: F) -> (F::Output, u64) {
    crate::counting_spawns(async {
        let out = work.await;
        (out, crate::scoped_git_spawns())
    })
    .await
}

struct Fixture {
    _home: tempfile::TempDir,
    _root_dir: tempfile::TempDir,
    scratch: tempfile::TempDir,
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
    let id = RepoId::new(11);
    let path = root
        .init_bare(&git, id, uuid::Uuid::new_v4(), None)
        .await
        .expect("init");
    Fixture {
        _home: home,
        _root_dir: root_dir,
        scratch: tempfile::tempdir().expect("scratch"),
        git,
        root,
        id,
        path,
    }
}

/// Plumbing on the bare repository (test setup only; synthetic content).
fn plumb(repo: &Path, index: &Path, args: &[&str], input: Option<&[u8]>) -> String {
    use std::io::Write as _;
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .env("GIT_INDEX_FILE", index)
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
        stdin.write_all(input).expect("write");
    }
    drop(stdin);
    let out = child.wait_with_output().expect("wait");
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

impl Fixture {
    fn index(&self) -> PathBuf {
        self.scratch
            .path()
            .join(format!("index-{}", uuid::Uuid::new_v4()))
    }

    /// A commit whose tree holds `files` with `parents`.
    fn commit(&self, files: &[(&str, &str)], parents: &[&ObjectId]) -> ObjectId {
        let index = self.index();
        for (path, content) in files {
            let blob = plumb(
                &self.path,
                &index,
                &["hash-object", "-w", "--stdin"],
                Some(content.as_bytes()),
            );
            plumb(
                &self.path,
                &index,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("100644,{blob},{path}"),
                ],
                None,
            );
        }
        let tree = plumb(&self.path, &index, &["write-tree"], None);
        let mut args = vec![
            "commit-tree".to_owned(),
            tree,
            "-m".to_owned(),
            "c".to_owned(),
        ];
        for p in parents {
            args.push("-p".to_owned());
            args.push(p.as_str().to_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        ObjectId::parse(&plumb(&self.path, &index, &args, None)).expect("oid")
    }

    fn tree(&self, commit: &ObjectId) -> ObjectId {
        let index = self.index();
        ObjectId::parse(&plumb(
            &self.path,
            &index,
            &["rev-parse", &format!("{}^{{tree}}", commit.as_str())],
            None,
        ))
        .expect("tree")
    }
}

const BASE: &[(&str, &str)] = &[("README.md", "base\n"), ("docs/a.md", "a\n")];

/// Every pair answers exactly what `changed_paths` answers for it: commit
/// pairs and tree pairs, an empty diff, the same commit twice, nested
/// paths and a pair past `max_paths`.
#[tokio::test]
async fn changed_paths_batch_answers_what_changed_paths_answers() {
    let f = fixture().await;
    let base = f.commit(BASE, &[]);
    let one = f.commit(&[("README.md", "base\n"), ("docs/a.md", "b\n")], &[&base]);
    let many = f.commit(
        &[
            ("README.md", "x\n"),
            ("docs/a.md", "y\n"),
            ("docs/new/c.md", "c\n"),
            ("db/migrations/1.sql", "--\n"),
        ],
        &[&base],
    );
    let pairs = vec![
        PathPair::Commits {
            old: base.clone(),
            new: one.clone(),
        },
        PathPair::Commits {
            old: base.clone(),
            new: base.clone(),
        },
        PathPair::Commits {
            old: base.clone(),
            new: many.clone(),
        },
        PathPair::Trees {
            old: f.tree(&base),
            new: f.tree(&many),
        },
        PathPair::Commits {
            old: one.clone(),
            new: many.clone(),
        },
        PathPair::Trees {
            old: f.tree(&one),
            new: f.tree(&one),
        },
        PathPair::Commits {
            old: base.clone(),
            new: one.clone(),
        },
    ];
    for max_paths in [3, 100] {
        let (batch, spawns) = counted(
            f.git
                .changed_paths_batch(&f.root, f.id, &pairs, max_paths, T),
        )
        .await;
        let batch = batch.expect("batch");
        assert_eq!(spawns, 1, "one git for every pair");
        let mut alone = Vec::new();
        for pair in &pairs {
            let (old, new) = match pair {
                PathPair::Commits { old, new } | PathPair::Trees { old, new } => (old, new),
            };
            alone.push(
                f.git
                    .changed_paths(&f.root, f.id, old, new, max_paths, T)
                    .await
                    .expect("alone"),
            );
        }
        assert_eq!(batch, alone, "max_paths {max_paths}");
    }
    let complete = f
        .git
        .changed_paths_batch(&f.root, f.id, &pairs[..3], 100, T)
        .await
        .expect("batch");
    assert_eq!(complete[1], ChangedPaths::Complete(Vec::new()));
    assert_eq!(
        complete[2],
        ChangedPaths::Complete(vec![
            "README.md".to_owned(),
            "db/migrations/1.sql".to_owned(),
            "docs/a.md".to_owned(),
            "docs/new/c.md".to_owned(),
        ])
    );
    // Nothing asked: no git.
    let (none, spawns) = counted(f.git.changed_paths_batch(&f.root, f.id, &[], 100, T)).await;
    assert!(none.expect("empty").is_empty());
    assert_eq!(spawns, 0);
}

/// A pair git cannot answer (a missing object) fails the whole call: no
/// answer is guessed for the others.
#[tokio::test]
async fn changed_paths_batch_fails_whole_on_a_missing_object() {
    let f = fixture().await;
    let base = f.commit(BASE, &[]);
    let one = f.commit(&[("README.md", "one\n")], &[&base]);
    let missing = ObjectId::parse(&"ab".repeat(20)).expect("oid");
    for pairs in [
        vec![
            PathPair::Commits {
                old: base.clone(),
                new: one.clone(),
            },
            PathPair::Commits {
                old: missing.clone(),
                new: one.clone(),
            },
        ],
        vec![
            PathPair::Commits {
                old: base.clone(),
                new: missing.clone(),
            },
            PathPair::Commits {
                old: base.clone(),
                new: one.clone(),
            },
        ],
        vec![PathPair::Trees {
            old: f.tree(&base),
            new: missing.clone(),
        }],
    ] {
        let failed = f
            .git
            .changed_paths_batch(&f.root, f.id, &pairs, 100, T)
            .await;
        assert!(failed.is_err(), "{pairs:?}: {failed:?}");
    }
}

/// The per-pair decision is `changed_paths`' own: past the byte cap or
/// `max_paths` `TooMany`, a non-UTF-8 path `NonUtf8`, the first in order.
#[test]
fn decide_paths_is_the_one_pair_decision() {
    let a: &[u8] = b"a";
    let bad: &[u8] = b"\xff";
    assert_eq!(
        decide_paths(&[a, a], 2),
        ChangedPaths::Complete(vec!["a".to_owned(), "a".to_owned()])
    );
    assert_eq!(decide_paths(&[a, a, a], 2), ChangedPaths::TooMany);
    assert_eq!(decide_paths(&[a, bad], 2), ChangedPaths::NonUtf8);
    assert_eq!(decide_paths(&[a, a, bad], 2), ChangedPaths::TooMany);
    let long = vec![b'x'; 5000];
    assert_eq!(decide_paths(&[long.as_slice()], 1), ChangedPaths::TooMany);
}

/// Every pair's trial merge is `merge_tree`'s: the same clean tree, the
/// same conflicted paths, the cut list at `max_files`.
#[tokio::test]
async fn merge_trees_batch_answers_what_merge_tree_answers() {
    let f = fixture().await;
    let base = f.commit(BASE, &[]);
    let a = f.commit(
        &[
            ("README.md", "base\n"),
            ("docs/a.md", "a\n"),
            ("a.txt", "a\n"),
        ],
        &[&base],
    );
    let b = f.commit(
        &[
            ("README.md", "base\n"),
            ("docs/a.md", "a\n"),
            ("b.txt", "b\n"),
        ],
        &[&base],
    );
    let c = f.commit(&[("README.md", "c\n"), ("docs/a.md", "c\n")], &[&base]);
    let d = f.commit(&[("README.md", "d\n"), ("docs/a.md", "d\n")], &[&base]);
    let pairs = vec![
        (a.clone(), b.clone()),
        (c.clone(), d.clone()),
        (base.clone(), a.clone()),
        (a.clone(), c.clone()),
    ];
    for max_files in [1, 100] {
        let limits = MergeTreeLimits {
            max_files,
            ..MergeTreeLimits::default()
        };
        let (batch, spawns) = counted(f.git.merge_trees_batch(&f.root, f.id, &pairs, limits)).await;
        let batch = batch.expect("batch").expect("git 2.40 or later");
        assert_eq!(spawns, 1);
        let mut alone = Vec::new();
        for (target, head) in &pairs {
            alone.push(
                f.git
                    .merge_tree(&f.root, f.id, target, head, limits)
                    .await
                    .expect("alone"),
            );
        }
        assert_eq!(batch, alone, "max_files {max_files}");
    }
    assert!(matches!(
        f.git
            .merge_trees_batch(&f.root, f.id, &pairs[1..2], MergeTreeLimits::default())
            .await
            .expect("batch")
            .expect("supported")[0],
        MergeTree::Conflicted { ref files, files_truncated: false } if files.len() == 2
    ));
}

/// A merge git refuses (unrelated histories, a missing object) fails the
/// whole call.
#[tokio::test]
async fn merge_trees_batch_fails_whole_when_one_merge_fails() {
    let f = fixture().await;
    let base = f.commit(BASE, &[]);
    let a = f.commit(&[("a.txt", "a\n")], &[&base]);
    let unrelated = f.commit(&[("z.txt", "z\n")], &[]);
    let missing = ObjectId::parse(&"cd".repeat(20)).expect("oid");
    for pairs in [
        vec![(base.clone(), a.clone()), (base.clone(), unrelated.clone())],
        vec![(base.clone(), missing.clone()), (base.clone(), a.clone())],
    ] {
        let failed = f
            .git
            .merge_trees_batch(&f.root, f.id, &pairs, MergeTreeLimits::default())
            .await;
        assert!(failed.is_err(), "{failed:?}");
    }
}

/// A fake git for which `merge-tree --stdin` is a usage error (git 2.38
/// and 2.39); anything else runs the real git.
fn without_merge_tree_stdin(home: &Path, dir: &Path) -> Git {
    #[cfg(windows)]
    let (path, body) = (
        dir.join("git.cmd"),
        "@echo off\r\necho %* | findstr /c:\"merge-tree\" >nul\r\nif errorlevel 1 goto real\r\n\
         echo %* | findstr /c:\"--stdin\" >nul\r\nif errorlevel 1 goto real\r\n\
         echo error: unknown option `stdin' 1>&2\r\nexit /b 129\r\n:real\r\ngit.exe %*\r\n"
            .to_owned(),
    );
    #[cfg(unix)]
    let (path, body) = (
        dir.join("git"),
        "#!/bin/sh\ncase \" $* \" in *\" merge-tree \"*\" --stdin \"*) \
         echo \"error: unknown option \\`stdin'\" >&2; exit 129;; esac\nexec git \"$@\"\n"
            .to_owned(),
    );
    crate::test_git::write_script(&path, &body);
    Git::new(GitConfig::new(path, home))
}

/// A git without `--stdin` answers `None` once, and the handle (and its
/// clones) never start git for it again.
#[tokio::test]
async fn a_git_without_merge_tree_stdin_is_asked_once() {
    let f = fixture().await;
    let base = f.commit(BASE, &[]);
    let a = f.commit(&[("a.txt", "a\n")], &[&base]);
    let fake_dir = tempfile::tempdir().expect("fake");
    let old = without_merge_tree_stdin(f._home.path(), fake_dir.path());
    let pairs = [(base.clone(), a.clone())];
    let (first, spawns) =
        counted(old.merge_trees_batch(&f.root, f.id, &pairs, MergeTreeLimits::default())).await;
    assert_eq!(first.expect("an answer"), None);
    assert_eq!(spawns, 1);
    let clone = old.clone();
    let (again, spawns) =
        counted(clone.merge_trees_batch(&f.root, f.id, &pairs, MergeTreeLimits::default())).await;
    assert_eq!(again.expect("an answer"), None);
    assert_eq!(spawns, 0, "remembered: no git");
    // The one-pair call still works on that git.
    let alone = clone
        .merge_tree(&f.root, f.id, &base, &a, MergeTreeLimits::default())
        .await
        .expect("merge-tree");
    assert!(matches!(alone, MergeTree::Clean { .. }));
}

#[tokio::test]
async fn trees_of_peels_each_commit_and_refuses_what_is_none() {
    let f = fixture().await;
    let base = f.commit(BASE, &[]);
    let a = f.commit(&[("a.txt", "a\n")], &[&base]);
    let trees = f
        .git
        .trees_of(&f.root, f.id, &[a.clone(), base.clone()], T)
        .await
        .expect("trees");
    assert_eq!(trees, vec![f.tree(&a), f.tree(&base)]);
    let missing = ObjectId::parse(&"ef".repeat(20)).expect("oid");
    assert!(f
        .git
        .trees_of(&f.root, f.id, &[a.clone(), missing], T)
        .await
        .is_err());
}

/// A train as the merge queue builds it — merge commits, a squash, a
/// fast-forward, a stacked merge request — walked once: every range and
/// every update's commit list is the set git lists for it alone, with
/// the same total and bottoms.
#[tokio::test]
async fn commit_graph_answers_the_ranges_and_lists_of_a_train() {
    let f = fixture().await;
    let base = f.commit(BASE, &[]);
    let h1a = f.commit(&[("one.txt", "1\n")], &[&base]);
    let h1 = f.commit(&[("one.txt", "1b\n")], &[&h1a]);
    // Stacked on h1's first commit.
    let h3 = f.commit(&[("three.txt", "3\n")], &[&h1a]);
    let h2 = f.commit(&[("two.txt", "2\n")], &[&base]);
    let t1 = f.commit(&[("t.txt", "1\n")], &[&base, &h1]); // merge commit
    let t2 = f.commit(&[("t.txt", "2\n")], &[&t1]); // squash of h2
    let t3 = f.commit(&[("t.txt", "3\n")], &[&t2, &h3]); // merge commit
    let h4 = f.commit(&[("four.txt", "4\n")], &[&t3]);
    let t4 = h4.clone(); // fast-forward
    let tips = [t4.clone(), h2.clone()];
    let graph = f
        .git
        .commit_graph(&f.root, f.id, &tips, &base, 100, T)
        .await
        .expect("walk")
        .expect("under the cap");
    assert_eq!(graph.base(), &base);
    let set = |ids: &[ObjectId]| ids.iter().cloned().collect::<BTreeSet<_>>();
    // Approval ranges (head above the base) and attribution ranges (head
    // above the train before it).
    for (head, below) in [
        (&h1, &base),
        (&h2, &base),
        (&h3, &base),
        (&h4, &base),
        (&h1, &base),
        (&h2, &t1),
        (&h3, &t2),
        (&h4, &t3),
        (&base, &base),
    ] {
        let alone = f
            .git
            .range_commits(&f.root, f.id, Some(below), head, 100, T)
            .await
            .expect("alone")
            .expect("under the cap");
        let walked = graph
            .range(head, below, 100)
            .expect("answered")
            .expect("cap");
        assert_eq!(
            set(&walked.commits),
            set(&alone.commits),
            "{head:?} ^{below:?}"
        );
        assert_eq!(
            set(&walked.bottoms),
            set(&alone.bottoms),
            "{head:?} ^{below:?}"
        );
        assert_eq!(walked.commits.len(), alone.commits.len());
    }
    // The landing's commit lists, update by update.
    let name = RefName::parse("refs/heads/main").expect("name");
    for (old, new) in [(&base, &t1), (&t1, &t2), (&t2, &t3), (&t3, &t4)] {
        let query = CommitQuery {
            name: name.clone(),
            old: old.as_str().to_owned(),
            new: new.as_str().to_owned(),
        };
        let alone = f
            .git
            .new_commits(&f.root, f.id, &[query], "test", T)
            .await
            .expect("alone")
            .pop()
            .expect("one")
            .expect("listed");
        let walked = graph.new_commits(old, new).expect("answered");
        assert_eq!(walked.total, alone.total, "{old:?}..{new:?}");
        assert!(!walked.partial);
        assert_eq!(
            walked.commits.iter().collect::<BTreeSet<_>>(),
            alone.commits.iter().collect::<BTreeSet<_>>(),
            "{old:?}..{new:?}"
        );
        assert_eq!(
            walked.commits.first(),
            alone.commits.first(),
            "the new tip first"
        );
    }
    // Over a range's own cap: too long, as `range_commits` says.
    assert_eq!(graph.range(&h4, &base, 2).expect("answered"), None);
    // Not answered here: a head outside the walk, a `below` that does not
    // reach the base (h3 does not), a commit the walk never saw.
    let outside = f.commit(&[("x.txt", "x\n")], &[&base]);
    assert!(graph.range(&outside, &base, 100).is_none());
    assert!(graph.range(&h4, &outside, 100).is_none());
    assert!(graph.new_commits(&h2, &t4).is_some(), "h2 reaches the base");
    let unrelated = f.commit(&[("u.txt", "u\n")], &[]);
    let walk_u = f
        .git
        .commit_graph(
            &f.root,
            f.id,
            &[unrelated.clone(), h2.clone()],
            &base,
            100,
            T,
        )
        .await
        .expect("walk")
        .expect("cap");
    assert!(
        walk_u.range(&h2, &unrelated, 100).is_none(),
        "unrelated never reaches the base"
    );
    // The walk's own cap.
    let capped = f
        .git
        .commit_graph(&f.root, f.id, &tips, &base, 3, T)
        .await
        .expect("walk");
    assert!(capped.is_none());
    // No tips: nothing to walk, no git.
    let (empty, spawns) = counted(f.git.commit_graph(&f.root, f.id, &[], &base, 3, T)).await;
    let empty = empty.expect("walk").expect("empty");
    assert_eq!(spawns, 0);
    assert_eq!(
        empty
            .range(&base, &base, 3)
            .expect("base")
            .expect("cap")
            .commits
            .len(),
        0
    );
}

/// The walk keeps the merge bases `merge-base` answers where it decides
/// them — a head on the base, a stacked head, an unrelated head — and
/// leaves to git a head the base reaches (outside the walk: it might be a
/// peeled id) and a head its walk leaves by two parents; the next
/// `merge_base` of a kept pair starts no git.
#[tokio::test]
async fn prime_merge_bases_keeps_what_merge_base_answers() {
    let f = fixture().await;
    let root = f.commit(BASE, &[]);
    let side = f.commit(&[("side.txt", "s\n")], &[&root]);
    let base = f.commit(&[("b.txt", "b\n")], &[&root]);
    let on_base = f.commit(&[("one.txt", "1\n")], &[&base]);
    let stacked = f.commit(&[("two.txt", "2\n")], &[&on_base]);
    let old = root.clone(); // the base reaches it
    let unrelated = f.commit(&[("u.txt", "u\n")], &[]);
    // Merges side and base: its walk leaves by root and by base (one
    // reaches the other) — not decided by the walk, git answers.
    let cross = f.commit(&[("x.txt", "x\n")], &[&side, &base]);
    // A true criss-cross with `cross`: two merge bases (base and side).
    let cross_base = f.commit(&[("y.txt", "y\n")], &[&base, &side]);
    let heads = [
        on_base.clone(),
        stacked.clone(),
        unrelated.clone(),
        old.clone(),
        cross.clone(),
    ];
    let (kept, spawns) = counted(
        f.git
            .prime_merge_bases(&f.root, f.id, &base, &heads, 100, T),
    )
    .await;
    assert_eq!(kept.expect("walk"), 3);
    assert_eq!(spawns, 1);
    let alone = Git::new(GitConfig::new("git", f._home.path()));
    for head in &heads[..3] {
        let (primed, spawns) = counted(f.git.merge_base(&f.root, f.id, &base, head, T)).await;
        assert_eq!(spawns, 0, "kept: {head:?}");
        let asked = alone
            .merge_base(&f.root, f.id, &base, head, T)
            .await
            .expect("git");
        assert_eq!(primed.expect("memo"), asked, "{head:?}");
    }
    for head in [&old, &cross] {
        let (asked, spawns) = counted(f.git.merge_base(&f.root, f.id, &base, head, T)).await;
        assert_eq!(spawns, 1, "not decided by the walk: git answers {head:?}");
        assert!(asked.is_ok());
    }
    // The criss-cross pair is not decided; on_base above it is.
    let (kept, _) = counted(f.git.prime_merge_bases(
        &f.root,
        f.id,
        &cross_base,
        &[cross.clone(), on_base.clone()],
        100,
        T,
    ))
    .await;
    assert_eq!(kept.expect("walk"), 1, "on_base only");
    // Known, or fewer than two unknown: no walk.
    let (kept, spawns) =
        counted(
            f.git
                .prime_merge_bases(&f.root, f.id, &base, &heads[..2], 100, T),
        )
        .await;
    assert_eq!((kept.expect("none"), spawns), (0, 0));
}
