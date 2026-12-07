#![allow(clippy::expect_used, clippy::unwrap_used)] // tests may fail loudly

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use forge_core::{ObjectId, RefName, RepoId};
use forge_errors::ErrorCode;

use super::*;
use crate::file_commit::{FilePath, ObjectsChange};
use crate::{GitConfig, RefChange};

const T: Duration = Duration::from_secs(20);

struct Fixture {
    _home: tempfile::TempDir,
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
    let id = RepoId::new(12);
    let path = root
        .init_bare(&git, id, uuid::Uuid::new_v4(), None)
        .await
        .expect("init");
    Fixture {
        _home: home,
        _root_dir: root_dir,
        git,
        root,
        id,
        path,
    }
}

fn plumb(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

fn ident(name: &str) -> CommitIdentity {
    CommitIdentity::new(name, &format!("{name}@example.test"), name).expect("identity")
}

fn name(s: &str) -> RefName {
    RefName::parse(s).expect("ref")
}

async fn root_commit(f: &Fixture, content: &str) -> ObjectId {
    let path = FilePath::parse("notes/part.toml").expect("path");
    let alice = ident("alice");
    f.git
        .write_tree_change(
            &f.root,
            f.id,
            &ObjectsChange {
                parent: None,
                writes: &[(path, content.as_bytes())],
                removes: &[],
                message: "first",
                author: &alice,
                committer: &alice,
            },
            T,
        )
        .await
        .expect("objects")
}

#[tokio::test]
async fn objects_only_change_writes_no_ref() {
    let f = fixture().await;
    let commit = root_commit(&f, "a = 1\n").await;
    // The commit exists, but no ref names it.
    assert_eq!(
        plumb(&f.path, &["cat-file", "-t", commit.as_str()]),
        "commit"
    );
    assert_eq!(plumb(&f.path, &["for-each-ref"]), "");
    // A second change over it writes and removes.
    let alice = ident("alice");
    let next = f
        .git
        .write_tree_change(
            &f.root,
            f.id,
            &ObjectsChange {
                parent: Some(&commit),
                writes: &[(FilePath::parse("other/x.md").expect("p"), b"x\n")],
                removes: &[FilePath::parse("notes/part.toml").expect("p")],
                message: "second",
                author: &alice,
                committer: &alice,
            },
            T,
        )
        .await
        .expect("second");
    let listed = plumb(&f.path, &["ls-tree", "-r", "--name-only", next.as_str()]);
    assert_eq!(listed, "other/x.md");
}

#[tokio::test]
async fn a_tag_names_the_commit_with_the_tagger() {
    let f = fixture().await;
    let commit = root_commit(&f, "a = 1\n").await;
    let alice = ident("alice");
    let tag = f
        .git
        .make_tag(
            &f.root,
            f.id,
            &NewTag {
                commit: &commit,
                name: &name("refs/tags/notes/v1.0.0"),
                tagger: &alice,
                message: "notes 1.0.0",
                when: 1_800_000_000,
            },
            T,
        )
        .await
        .expect("tag");
    let body = plumb(&f.path, &["cat-file", "-p", tag.as_str()]);
    assert!(
        body.contains(&format!("object {}", commit.as_str())),
        "{body}"
    );
    assert!(body.contains("tag notes/v1.0.0"), "{body}");
    assert!(
        body.contains("tagger alice <alice@example.test> 1800000000 +0000"),
        "{body}"
    );
}

#[tokio::test]
async fn branch_and_tag_move_in_one_transaction() {
    let f = fixture().await;
    let first = root_commit(&f, "a = 1\n").await;
    let main = name("refs/heads/main");
    let tag_ref = name("refs/tags/notes/v1.0.0");
    let alice = ident("alice");
    let tag = f
        .git
        .make_tag(
            &f.root,
            f.id,
            &NewTag {
                commit: &first,
                name: &tag_ref,
                tagger: &alice,
                message: "notes 1.0.0",
                when: 1_800_000_000,
            },
            T,
        )
        .await
        .expect("tag");
    f.git
        .update_refs(
            &f.root,
            f.id,
            &[
                RefChange::Create {
                    name: main.clone(),
                    new: first.clone(),
                },
                RefChange::Create {
                    name: tag_ref.clone(),
                    new: tag.clone(),
                },
            ],
            T,
        )
        .await
        .expect("both");
    // A second change whose tag exists already: main must not move.
    let second = root_commit(&f, "a = 2\n").await;
    let err = f
        .git
        .update_refs(
            &f.root,
            f.id,
            &[
                RefChange::Update {
                    name: main.clone(),
                    new: second.clone(),
                    old: first.clone(),
                },
                RefChange::Create {
                    name: tag_ref.clone(),
                    new: second.clone(),
                },
            ],
            T,
        )
        .await
        .expect_err("the tag exists");
    assert_eq!(err.code(), ErrorCode::GitProcessFailed);
    let head = f
        .git
        .read_ref(&f.root, f.id, &main, T)
        .await
        .expect("read")
        .expect("main");
    assert_eq!(head, first, "nothing of the refused transaction stays");
}

#[test]
fn the_tag_object_refuses_what_git_would_misread() {
    let commit = ObjectId::parse(&"a".repeat(40)).expect("oid");
    let alice = ident("alice");
    let base = |name: &'static str, message: &'static str| NewTag {
        commit: &commit,
        name: Box::leak(Box::new(RefName::parse(name).expect("ref"))),
        tagger: Box::leak(Box::new(alice.clone())),
        message,
        when: 1,
    };
    assert!(tag_object(&base("refs/heads/main", "m")).is_err());
    assert!(tag_object(&base("refs/tags/x", "a\0b")).is_err());
    assert!(tag_object(&base("refs/tags/x", "a\r\nb")).is_err());
    assert!(tag_object(&base("refs/tags/x", "-----BEGIN PGP SIGNATURE-----")).is_err());
    let ok = String::from_utf8(tag_object(&base("refs/tags/x", "m")).expect("ok")).expect("utf8");
    assert!(ok.ends_with("\n\nm\n"), "{ok}");
}

/// Review of 091ddffc: a resumed authoring records `main` from the
/// commit's parent.
#[tokio::test]
async fn commit_parents_names_the_parent_or_none() {
    let f = fixture().await;
    let root = root_commit(&f, "a\n").await;
    assert!(f
        .git
        .commit_parents(&f.root, f.id, &root, T)
        .await
        .expect("root")
        .is_empty());
    let path = FilePath::parse("notes/part.toml").expect("path");
    let alice = ident("alice");
    let child = f
        .git
        .write_tree_change(
            &f.root,
            f.id,
            &ObjectsChange {
                parent: Some(&root),
                writes: &[(path, b"b\n".as_slice())],
                removes: &[],
                message: "second",
                author: &alice,
                committer: &alice,
            },
            T,
        )
        .await
        .expect("child");
    assert_eq!(
        f.git
            .commit_parents(&f.root, f.id, &child, T)
            .await
            .expect("child"),
        vec![root]
    );
}
