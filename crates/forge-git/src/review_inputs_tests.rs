#![allow(clippy::expect_used, clippy::unwrap_used)] // tests may fail loudly

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use forge_core::{ObjectId, RepoId};

use super::*;
use crate::GitConfig;

const T: Duration = Duration::from_secs(20);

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
    let id = RepoId::new(9);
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
    /// A commit whose tree holds `files` (nested paths allowed; `mode`
    /// 100644 unless given) on top of `parent`.
    fn commit(&self, files: &[(&str, &[u8])], parent: Option<&ObjectId>) -> ObjectId {
        self.commit_modes(
            &files
                .iter()
                .map(|(p, c)| (*p, *c, "100644"))
                .collect::<Vec<_>>(),
            parent,
        )
    }

    fn commit_modes(&self, files: &[(&str, &[u8], &str)], parent: Option<&ObjectId>) -> ObjectId {
        let index = self
            .scratch
            .path()
            .join(format!("index-{}", uuid::Uuid::new_v4()));
        for (path, content, mode) in files {
            let blob = plumb(
                &self.path,
                &index,
                &["hash-object", "-w", "--stdin"],
                Some(content),
            );
            plumb(
                &self.path,
                &index,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("{mode},{blob},{path}"),
                ],
                None,
            );
        }
        let tree = plumb(&self.path, &index, &["write-tree"], None);
        let mut args = vec!["commit-tree", tree.as_str(), "-m", "c"];
        let p;
        if let Some(parent) = parent {
            p = parent.as_str().to_owned();
            args.push("-p");
            args.push(&p);
        }
        ObjectId::parse(&plumb(&self.path, &index, &args, None)).expect("oid")
    }
}

/// ADR-0024 §9: renames are a deletion and an addition (both owners are
/// needed), nested paths are listed in full.
#[tokio::test]
async fn changed_paths_count_a_rename_as_both_paths() {
    let f = fixture().await;
    let base = f.commit(&[("src/a.rs", b"one\n"), ("docs/x.md", b"x\n")], None);
    let head = f.commit(
        &[("src/b.rs", b"one\n"), ("docs/x.md", b"y\n")],
        Some(&base),
    );
    let paths = f
        .git
        .changed_paths(&f.root, f.id, &base, &head, 100, T)
        .await
        .expect("diff");
    assert_eq!(
        paths,
        ChangedPaths::Complete(vec![
            "docs/x.md".to_owned(),
            "src/a.rs".to_owned(),
            "src/b.rs".to_owned()
        ])
    );
    let capped = f
        .git
        .changed_paths(&f.root, f.id, &base, &head, 2, T)
        .await
        .expect("diff");
    assert_eq!(capped, ChangedPaths::TooMany);
}

/// M3 X6: the deleted paths only — a rename's old path, not its new one,
/// nor a modified path.
#[tokio::test]
async fn deleted_paths_list_only_what_was_removed() {
    let f = fixture().await;
    let base = f.commit(&[("src/a.rs", b"one\n"), ("docs/x.md", b"x\n")], None);
    let head = f.commit(
        &[("src/b.rs", b"one\n"), ("docs/x.md", b"y\n")],
        Some(&base),
    );
    let paths = f
        .git
        .deleted_paths(&f.root, f.id, &base, &head, 100, T)
        .await
        .expect("diff");
    assert_eq!(paths, ChangedPaths::Complete(vec!["src/a.rs".to_owned()]));
}

/// Plan 18 S4: the entries of a diff for the path sets — a deletion is
/// marked, a symbolic link and a submodule are special, a rename is a
/// deletion and an addition, and a listing past the cap is incomplete
/// (never a shorter complete one).
#[tokio::test]
async fn changed_path_entries_mark_deletions_and_special_modes() {
    use forge_core::merge_paths::{ChangedPath, Incomplete};
    let f = fixture().await;
    let base = f.commit(
        &[
            ("src/a.rs", b"one\n"),
            ("docs/x.md", b"x\n"),
            ("keep.txt", b"k\n"),
        ],
        None,
    );
    let head = f.commit_modes(
        &[
            ("src/b.rs", b"one\n", "100644"),
            ("docs/x.md", b"y\n", "100644"),
            ("keep.txt", b"k\n", "100644"),
            ("link", b"keep.txt", "120000"),
        ],
        Some(&base),
    );
    let entry = |path: &str, deleted: bool, special: bool| ChangedPath {
        path: path.to_owned(),
        deleted,
        special,
    };
    let entries = f
        .git
        .changed_path_entries(&f.root, f.id, &base, &head, 100, T)
        .await
        .expect("diff");
    assert_eq!(
        entries,
        Ok(vec![
            entry("docs/x.md", false, false),
            entry("link", false, true),
            entry("src/a.rs", true, false),
            entry("src/b.rs", false, false),
        ])
    );
    // The other way round the link is deleted: still special.
    let back = f
        .git
        .changed_path_entries(&f.root, f.id, &head, &base, 100, T)
        .await
        .expect("diff");
    assert!(back.expect("complete").contains(&entry("link", true, true)));
    let capped = f
        .git
        .changed_path_entries(&f.root, f.id, &base, &head, 3, T)
        .await
        .expect("diff");
    assert_eq!(capped, Err(Incomplete::TooMany));
    let same = f
        .git
        .changed_path_entries(&f.root, f.id, &head, &head, 100, T)
        .await
        .expect("diff");
    assert_eq!(same, Ok(Vec::new()));
}

/// Review (MEDIUM): the listing is read up to a bound that does not grow
/// with the longest possible path — the raw fields of the capped entries
/// and one set budget of path bytes, 4 MiB at the most — and a listing
/// longer than what is read is incomplete (`too_large`), never a shorter
/// complete one.
#[tokio::test]
async fn changed_path_entries_read_a_bounded_listing() {
    use forge_core::merge_paths::{Incomplete, PATHS_MAX_LIMIT, SET_BYTES_MAX};
    assert_eq!(entry_listing_cap(0), SET_BYTES_MAX);
    assert_eq!(entry_listing_cap(5000), 5000 * 160 + SET_BYTES_MAX);
    assert!(entry_listing_cap(5000) < 2 * 1024 * 1024);
    assert_eq!(entry_listing_cap(PATHS_MAX_LIMIT), 4 * 1024 * 1024);
    assert_eq!(entry_listing_cap(usize::MAX), 4 * 1024 * 1024);

    let f = fixture().await;
    let base = f.commit(&[("keep.txt", b"k\n")], None);
    let head = f.commit(
        &[
            ("keep.txt", b"k\n"),
            ("docs/a.md", b"a\n"),
            ("docs/b.md", b"b\n"),
            ("docs/c.md", b"c\n"),
        ],
        Some(&base),
    );
    let whole = f
        .git
        .changed_path_entries(&f.root, f.id, &base, &head, 100, T)
        .await
        .expect("diff");
    assert_eq!(whole.map(|entries| entries.len()), Ok(3));
    // A git that stops reading after 150 bytes (one entry and a piece of
    // the next): the same question is "too large", whatever the path cap.
    let home = tempfile::tempdir().expect("home");
    let mut config = GitConfig::new("git", home.path());
    config.max_output_bytes = 150;
    let short = Git::new(config);
    let cut = short
        .changed_path_entries(&f.root, f.id, &base, &head, 100, T)
        .await
        .expect("diff");
    assert_eq!(cut, Err(Incomplete::TooLarge));
}

/// The records of a NUL-terminated output, read in place.
#[test]
fn records_are_the_nul_terminated_pieces() {
    let all = |bytes: &'static [u8]| records(bytes).collect::<Vec<_>>();
    assert_eq!(all(b"a\0bc\0"), [&b"a"[..], &b"bc"[..]]);
    assert_eq!(all(b"a\0bc\0cut"), [&b"a"[..], &b"bc"[..]]);
    assert_eq!(all(b"a\0\0"), [&b"a"[..], &b""[..]]);
    assert_eq!(all(b"\0"), [&b""[..]]);
    assert!(all(b"").is_empty());
    assert!(all(b"no terminator").is_empty());
}

#[tokio::test]
async fn range_commits_are_capped() {
    let f = fixture().await;
    let base = f.commit(&[("a", b"0\n")], None);
    let one = f.commit(&[("a", b"1\n")], Some(&base));
    let two = f.commit(&[("a", b"2\n")], Some(&one));
    let range = f
        .git
        .range_commits(&f.root, f.id, Some(&base), &two, 10, T)
        .await
        .expect("rev-list");
    let range = range.expect("in cap");
    assert_eq!(range.commits, vec![two.clone(), one.clone()]);
    assert_eq!(
        range.bottoms,
        vec![one.clone()],
        "the oldest commit of the range"
    );
    let all = f
        .git
        .range_commits(&f.root, f.id, None, &two, 10, T)
        .await
        .expect("rev-list");
    assert_eq!(all.map(|c| c.commits.len()), Some(3));
    let over = f
        .git
        .range_commits(&f.root, f.id, Some(&base), &two, 1, T)
        .await
        .expect("rev-list");
    assert_eq!(over, None);
}

/// `.forge/CODEOWNERS` wins over `CODEOWNERS`; a file past the cap and a
/// symlink are reported, never read as empty.
#[tokio::test]
async fn codeowners_file_is_read_from_the_commit() {
    let f = fixture().await;
    let none = f.commit(&[("README", b"r\n")], None);
    assert_eq!(
        f.git
            .codeowners_file(&f.root, f.id, &none, 1024, T)
            .await
            .expect("read"),
        CodeownersFile::Absent
    );
    let root_only = f.commit(&[("CODEOWNERS", b"* @a\n")], None);
    assert_eq!(
        f.git
            .codeowners_file(&f.root, f.id, &root_only, 1024, T)
            .await
            .expect("read"),
        CodeownersFile::Found {
            path: "CODEOWNERS",
            bytes: b"* @a\n".to_vec()
        }
    );
    let both = f.commit(
        &[("CODEOWNERS", b"* @a\n"), (".forge/CODEOWNERS", b"* @b\n")],
        None,
    );
    assert_eq!(
        f.git
            .codeowners_file(&f.root, f.id, &both, 1024, T)
            .await
            .expect("read"),
        CodeownersFile::Found {
            path: ".forge/CODEOWNERS",
            bytes: b"* @b\n".to_vec()
        }
    );
    assert_eq!(
        f.git
            .codeowners_file(&f.root, f.id, &both, 3, T)
            .await
            .expect("read"),
        CodeownersFile::TooLarge {
            path: ".forge/CODEOWNERS"
        }
    );
    let link = f.commit_modes(&[("CODEOWNERS", b"elsewhere", "120000")], None);
    assert_eq!(
        f.git
            .codeowners_file(&f.root, f.id, &link, 1024, T)
            .await
            .expect("read"),
        CodeownersFile::NotAFile { path: "CODEOWNERS" }
    );
}

/// ADR-0037 Amendment 2026-11-30 j: after one `--raw` read of a pair, the
/// same pair's entries, changed paths and deleted paths are answered
/// without git, the same as a fresh handle's git answers (a rename is a
/// deletion and an addition; the path cap cuts the same). The other order
/// is another question; a clone of the handle shares what it keeps.
#[tokio::test]
async fn a_kept_raw_diff_answers_the_same_pair_without_git() {
    let f = fixture().await;
    let base = f.commit(
        &[
            ("src/a.rs", b"one\n"),
            ("docs/x.md", b"x\n"),
            ("keep", b"k\n"),
        ],
        None,
    );
    let head = f.commit(
        &[
            ("src/b.rs", b"one\n"),
            ("docs/x.md", b"y\n"),
            ("keep", b"k\n"),
        ],
        Some(&base),
    );
    let home = tempfile::tempdir().expect("home");
    let fresh = || Git::new(GitConfig::new("git", home.path()));
    let want = (
        fresh()
            .changed_path_entries(&f.root, f.id, &base, &head, 100, T)
            .await
            .expect("git"),
        fresh()
            .changed_paths(&f.root, f.id, &base, &head, 100, T)
            .await
            .expect("git"),
        fresh()
            .deleted_paths(&f.root, f.id, &base, &head, 100, T)
            .await
            .expect("git"),
        fresh()
            .changed_paths(&f.root, f.id, &base, &head, 2, T)
            .await
            .expect("git"),
    );
    assert_eq!(want.2, ChangedPaths::Complete(vec!["src/a.rs".to_owned()]));
    assert_eq!(want.3, ChangedPaths::TooMany);
    let clone = f.git.clone(); // clone: shares the kept diffs
    let (got, spawned) = crate::counting_spawns(async {
        let entries = f
            .git
            .changed_path_entries(&f.root, f.id, &base, &head, 100, T)
            .await
            .expect("first");
        let again = clone
            .changed_path_entries(&f.root, f.id, &base, &head, 100, T)
            .await
            .expect("kept");
        assert_eq!(entries, again);
        let got = (
            again,
            clone
                .changed_paths(&f.root, f.id, &base, &head, 100, T)
                .await
                .expect("kept"),
            clone
                .deleted_paths(&f.root, f.id, &base, &head, 100, T)
                .await
                .expect("kept"),
            clone
                .changed_paths(&f.root, f.id, &base, &head, 2, T)
                .await
                .expect("kept"),
        );
        (got, crate::scoped_git_spawns())
    })
    .await;
    assert_eq!(spawned, 1, "one diff-tree for all four");
    assert_eq!(got, want);
    let (back, spawned) = crate::counting_spawns(async {
        let back = f
            .git
            .deleted_paths(&f.root, f.id, &head, &base, 100, T)
            .await
            .expect("git");
        (back, crate::scoped_git_spawns())
    })
    .await;
    assert_eq!(spawned, 1, "the other order asks git");
    assert_eq!(back, ChangedPaths::Complete(vec!["src/b.rs".to_owned()]));
}

/// ADR-0037 Amendment 2026-11-30 k: a target that moved forward answers
/// the commits it added (git's `rev-list`), and only when the earlier tip
/// is an ancestor of the later one: not for a tip that moved elsewhere,
/// nor for a move longer than the cap; the same tip is no move.
#[tokio::test]
async fn a_forward_move_lists_the_commits_it_added() {
    let f = fixture().await;
    let t1 = f.commit(&[("a", b"1\n")], None);
    let t2 = f.commit(&[("a", b"2\n")], Some(&t1));
    let t3 = f.commit(&[("a", b"3\n")], Some(&t2));
    let elsewhere = f.commit(&[("b", b"1\n")], None);
    let moved = |a: &ObjectId, b: &ObjectId, cap: usize| {
        let (a, b) = (a.clone(), b.clone());
        let g = f.git.clone();
        let root = f.root.clone();
        let id = f.id;
        async move {
            g.moved_since(&root, id, (&a, &b), cap, T)
                .await
                .expect("git")
        }
    };
    assert_eq!(
        moved(&t1, &t3, 10).await,
        Some(vec![t3.clone(), t2.clone()])
    );
    assert_eq!(moved(&t2, &t3, 10).await, Some(vec![t3.clone()]));
    assert_eq!(moved(&t3, &t3, 10).await, Some(Vec::new()));
    assert_eq!(moved(&t3, &t1, 10).await, None, "backwards");
    assert_eq!(moved(&elsewhere, &t3, 10).await, None, "unrelated");
    assert_eq!(moved(&t1, &t3, 1).await, None, "past the cap");
}

/// Plan 16 §11.5 P4: one named file of a commit (the agent lock the merge
/// gate reads): absent, found, past the cap, not a regular file.
#[tokio::test]
async fn a_named_file_is_read_from_the_commit() {
    let f = fixture().await;
    const LOCK: &str = ".gitstation/agent.lock.json";
    let none = f.commit(&[("README", b"r\n")], None);
    assert_eq!(
        f.git
            .file_at(&f.root, f.id, &none, LOCK, 1024, T)
            .await
            .expect("read"),
        CodeownersFile::Absent
    );
    let with = f.commit(&[(LOCK, b"{}\n"), ("README", b"r\n")], None);
    assert_eq!(
        f.git
            .file_at(&f.root, f.id, &with, LOCK, 1024, T)
            .await
            .expect("read"),
        CodeownersFile::Found {
            path: LOCK,
            bytes: b"{}\n".to_vec()
        }
    );
    assert_eq!(
        f.git
            .file_at(&f.root, f.id, &with, LOCK, 1, T)
            .await
            .expect("read"),
        CodeownersFile::TooLarge { path: LOCK }
    );
    let link = f.commit_modes(&[(LOCK, b"elsewhere", "120000")], None);
    assert_eq!(
        f.git
            .file_at(&f.root, f.id, &link, LOCK, 1024, T)
            .await
            .expect("read"),
        CodeownersFile::NotAFile { path: LOCK }
    );
}
