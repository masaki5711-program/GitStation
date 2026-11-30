#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)] // tests may fail loudly
//! ADR-0037 Amendment 2026-11-30 k: the tree diff built through the
//! long-lived process is byte for byte git's `diff-tree --no-renames -r -z
//! --raw`, and a primed pair answers the diff readers without git
//! (synthetic content, real git).

use std::time::Duration;

use forge_core::ObjectId;

use super::objects::RawEntry;
use super::tests::{blob, commit, fixture, mktree, plumb, Fixture};
use super::*;
use crate::review_inputs::ChangedPaths;
use crate::{Git, GitConfig};

const T: Duration = Duration::from_secs(20);

fn without_batch() -> BrowseLimits {
    BrowseLimits {
        batch_per_repo: 0,
        ..BrowseLimits::default()
    }
}

/// git's own output (raw bytes).
fn git_raw(repo: &std::path::Path, a: &str, b: &str) -> Vec<u8> {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["diff-tree", "--no-renames", "-r", "-z", "--raw", a, b])
        .output()
        .expect("git");
    assert!(out.status.success(), "diff-tree {a} {b}");
    out.stdout
}

fn oid(s: &str) -> ObjectId {
    ObjectId::parse(s).expect("oid")
}

/// Trees with every shape the walk meets: nested directories, an
/// executable, a symlink, names git orders as directories (`spec`,
/// `spec.md`, `specx`, `spec-`), a file that becomes a directory and back,
/// a whole directory added and removed, spaces and non-ASCII names.
fn trees(f: &Fixture) -> Vec<String> {
    let p = f.path.as_path();
    let x = blob(p, b"x\n");
    let y = blob(p, b"y\n");
    let run = blob(p, b"#!/bin/sh\n");
    let deep = mktree(p, &[("100644", "blob", &x, "b.md")]);
    let deep2 = mktree(p, &[("100644", "blob", &y, "b.md")]);
    let spec = mktree(
        p,
        &[
            ("100644", "blob", &x, "a.md"),
            ("040000", "tree", &deep, "deep"),
            ("120000", "blob", &x, "link.md"),
        ],
    );
    let spec2 = mktree(
        p,
        &[
            ("100644", "blob", &y, "a.md"),
            ("040000", "tree", &deep2, "deep"),
            ("100644", "blob", &x, "link.md"),
            ("100644", "blob", &x, "new.md"),
        ],
    );
    let one = mktree(
        p,
        &[
            ("100644", "blob", &x, "README"),
            ("100644", "blob", &run, "run.sh"),
            ("040000", "tree", &spec, "spec"),
            ("100644", "blob", &x, "spec.md"),
            ("100644", "blob", &x, "spec-"),
            ("040000", "tree", &deep, "specx"),
            ("100644", "blob", &x, "a b.txt"),
            ("100644", "blob", &x, "日本語.md"),
            ("100644", "blob", &x, "x"),
        ],
    );
    let two = mktree(
        p,
        &[
            ("100644", "blob", &y, "README"),
            ("100755", "blob", &run, "run.sh"),
            ("040000", "tree", &spec2, "spec"),
            ("100644", "blob", &x, "spec.md"),
            ("040000", "tree", &deep, "spec-"),
            ("100644", "blob", &x, "a b.txt"),
            ("100644", "blob", &y, "日本語.md"),
            ("040000", "tree", &deep, "x"),
            ("040000", "tree", &spec, "added"),
        ],
    );
    let three = mktree(p, &[("100644", "blob", &x, "README")]);
    let empty = mktree(p, &[]);
    vec![one, two, three, empty]
}

/// Every ordered pair of the trees, and of their commits, is git's diff
/// byte for byte (and the same tree twice is empty).
#[tokio::test]
async fn a_tree_diff_walked_through_the_long_lived_process_is_the_diff_tree_output() {
    let f = fixture().await;
    let trees = trees(&f);
    let commits: Vec<String> = trees.iter().map(|t| commit(&f.path, t, None)).collect();
    let b = f.browser(BrowseLimits::default());
    let dir = f.storage.existing(f.id).expect("dir");
    let mut compared = 0;
    for ids in [&trees, &commits] {
        for a in ids {
            for c in ids {
                let walked = b
                    .fast_raw_diff(f.id, &dir, (a, c), 1 << 20, Deadline::new(T))
                    .await
                    .expect("walked");
                assert_eq!(
                    String::from_utf8_lossy(&walked),
                    String::from_utf8_lossy(&git_raw(&f.path, a, c)),
                    "{a} {c}"
                );
                compared += 1;
            }
        }
    }
    assert_eq!(compared, 32);
    // A tree against a commit is the same question as of their trees.
    let mixed = b
        .fast_raw_diff(
            f.id,
            &dir,
            (&trees[0], &commits[1]),
            1 << 20,
            Deadline::new(T),
        )
        .await
        .expect("walked");
    assert_eq!(mixed, git_raw(&f.path, &trees[0], &commits[1]));
}

/// A primed pair answers the entries, the changed and the deleted paths
/// (and the path cap) with no git process, the same as a fresh handle's
/// git; a clone of the handle shares it; the other order is another pair.
#[tokio::test]
async fn a_primed_pair_answers_the_diff_readers_without_git() {
    let f = fixture().await;
    let trees = trees(&f);
    let (base, head) = (
        oid(&commit(&f.path, &trees[0], None)),
        oid(&commit(&f.path, &trees[1], None)),
    );
    let home = tempfile::tempdir().expect("home");
    let fresh = || Git::new(GitConfig::new("git", home.path()));
    let want = (
        fresh()
            .changed_path_entries(&f.storage, f.id, &base, &head, 100, T)
            .await
            .expect("git"),
        fresh()
            .changed_paths(&f.storage, f.id, &base, &head, 100, T)
            .await
            .expect("git"),
        fresh()
            .deleted_paths(&f.storage, f.id, &base, &head, 100, T)
            .await
            .expect("git"),
        fresh()
            .changed_paths(&f.storage, f.id, &base, &head, 2, T)
            .await
            .expect("git"),
    );
    assert_eq!(want.3, ChangedPaths::TooMany);
    let b = f.browser(BrowseLimits::default());
    // The first read starts the long-lived process (once).
    assert!(b.prime_raw_diff(&f.git, f.id, (&head, &head), T).await);
    let clone = f.git.clone(); // clone: shares the kept diffs
    let (got, spawned) = crate::counting_spawns(async {
        assert!(b.prime_raw_diff(&f.git, f.id, (&base, &head), T).await);
        assert!(
            b.prime_raw_diff(&clone, f.id, (&base, &head), T).await,
            "kept already"
        );
        let got = (
            clone
                .changed_path_entries(&f.storage, f.id, &base, &head, 100, T)
                .await
                .expect("kept"),
            clone
                .changed_paths(&f.storage, f.id, &base, &head, 100, T)
                .await
                .expect("kept"),
            clone
                .deleted_paths(&f.storage, f.id, &base, &head, 100, T)
                .await
                .expect("kept"),
            clone
                .changed_paths(&f.storage, f.id, &base, &head, 2, T)
                .await
                .expect("kept"),
        );
        (got, crate::scoped_git_spawns())
    })
    .await;
    assert_eq!(spawned, 0, "no git for the pair");
    assert_eq!(got, want);
    let (_, spawned) = crate::counting_spawns(async {
        let back = f
            .git
            .deleted_paths(&f.storage, f.id, &head, &base, 100, T)
            .await
            .expect("git");
        (back, crate::scoped_git_spawns())
    })
    .await;
    assert_eq!(spawned, 1, "the other order asks git");
}

/// Not answered (git asks, as before): a submodule record (git may hide
/// those), more trees than the walk reads, an output past the bound, a
/// tree not in git's order, a missing object, no long-lived process. A
/// submodule the same on both sides is skipped like git skips it.
#[tokio::test]
async fn what_the_walk_cannot_answer_is_left_to_git() {
    let f = fixture().await;
    let p = f.path.as_path();
    let x = blob(p, b"x\n");
    let y = blob(p, b"y\n");
    let inner = mktree(p, &[("100644", "blob", &x, "x")]);
    let sub1 = commit(p, &inner, None);
    let sub2 = commit(p, &inner, Some(&sub1));
    let with = |sub: &str, file: &str| {
        mktree(
            p,
            &[
                ("160000", "commit", sub, "sub"),
                ("100644", "blob", file, "f"),
            ],
        )
    };
    let b = f.browser(BrowseLimits::default());
    let dir = f.storage.existing(f.id).expect("dir");
    let d = || Deadline::new(T);
    let (s1x, s2x, s1y) = (with(&sub1, &x), with(&sub2, &x), with(&sub1, &y));
    assert!(b
        .fast_raw_diff(f.id, &dir, (&s1x, &s2x), 1 << 20, d())
        .await
        .is_none());
    let same_sub = b
        .fast_raw_diff(f.id, &dir, (&s1x, &s1y), 1 << 20, d())
        .await
        .expect("walked");
    assert_eq!(same_sub, git_raw(p, &s1x, &s1y));
    // More trees than it reads.
    let (mut t1, mut t2) = (
        mktree(p, &[("100644", "blob", &x, "leaf")]),
        mktree(p, &[("100644", "blob", &y, "leaf")]),
    );
    for _ in 0..140 {
        t1 = mktree(p, &[("040000", "tree", &t1, "d")]);
        t2 = mktree(p, &[("040000", "tree", &t2, "d")]);
    }
    assert!(b
        .fast_raw_diff(f.id, &dir, (&t1, &t2), 1 << 20, d())
        .await
        .is_none());
    // Past the bound.
    let one = mktree(p, &[("100644", "blob", &x, "a")]);
    let two = mktree(p, &[("100644", "blob", &y, "a")]);
    let full = git_raw(p, &one, &two);
    assert!(b
        .fast_raw_diff(f.id, &dir, (&one, &two), full.len() - 1, d())
        .await
        .is_none());
    assert_eq!(
        b.fast_raw_diff(f.id, &dir, (&one, &two), full.len(), d())
            .await
            .expect("fits"),
        full
    );
    // A tree not in git's order (written as is).
    let mut raw = Vec::new();
    for name in ["b", "a"] {
        raw.extend_from_slice(format!("100644 {name}\0").as_bytes());
        raw.extend_from_slice(&hex(&x));
    }
    let unsorted = plumb(
        p,
        &["hash-object", "-t", "tree", "-w", "--stdin", "--literally"],
        Some(&raw),
    );
    assert!(b
        .fast_raw_diff(f.id, &dir, (&one, &unsorted), 1 << 20, d())
        .await
        .is_none());
    // A missing object.
    let missing = "1".repeat(40);
    assert!(b
        .fast_raw_diff(f.id, &dir, (&one, &missing), 1 << 20, d())
        .await
        .is_none());
    // No long-lived process: nothing primed, git answers.
    let none = f.browser(without_batch());
    let (a, c) = (oid(&one), oid(&two));
    assert!(!none.prime_raw_diff(&f.git, f.id, (&a, &c), T).await);
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn entry(mode: u32, name: &str) -> RawEntry {
    RawEntry {
        mode,
        name: name.as_bytes().to_vec(),
        oid: String::new(),
    }
}

/// git's `base_name_compare`: a directory sorts as if its name ended in
/// `/`.
#[test]
fn names_are_ordered_like_git() {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let cases = [
        (entry(0o100_644, "a"), entry(0o040_000, "a"), Less),
        (entry(0o040_000, "a"), entry(0o100_644, "a.b"), Greater),
        (entry(0o100_644, "a.b"), entry(0o040_000, "a"), Less),
        (entry(0o040_000, "a"), entry(0o100_644, "a0"), Less),
        (entry(0o040_000, "a"), entry(0o040_000, "a"), Equal),
        (entry(0o160_000, "a"), entry(0o040_000, "a"), Less),
        (entry(0o100_644, "ab"), entry(0o100_644, "a"), Greater),
    ];
    for (a, b, want) in cases {
        assert_eq!(
            super::tree_diff::name_order(&a, &b),
            want,
            "{:?} {:?}",
            a.name,
            b.name
        );
    }
}
