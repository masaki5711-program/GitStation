#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)] // tests may fail loudly
//! Plan 16 §11.2 P1 (ADR-0032 Amendment 2026-12-07 P1) against a migrated
//! database and real bare repositories: a person writes a community part
//! in the browser; the server keeps it in their private `<login>/agent-parts`
//! (one commit and an annotated tag in one ref transaction, recorded as
//! their push) and publishes it with the existing community path.
//! Synthetic users, keys and parts only.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use forge_auth::{prove, AccountKind, Action, Authorized, Credential, ParentCtx, Principal};
use forge_core::config::AgentConfig;
use forge_core::namespace_resolver::LookupFuture;
use forge_core::{
    PushRecord, PushRecorded, PushRecorder, PushedCommits, Pusher, RequestId, UserId, Visibility,
};
use forge_db::change::{Actor, ChangeContext};
use forge_db::test_support::FreshDb;
use forge_db::users::{self, NewUser};
use forge_db::Db;
use forge_errors::{ErrorCode, ForgeError};
use forge_git::browse::{BrowseLimits, Browser};
use forge_git::{Git, GitConfig, StorageRoot};
use forge_marketplace::authoring::check_draft;
use forge_marketplace::{Draft, Marketplace, MarketplaceRequest, PartAuthor};

/// A synthetic Ed25519 seed (never a real key).
const SEED: &str = "0707070707070707070707070707070707070707070707070707070707070707";

/// Fails the first `failures` records, then records in the database.
struct Flaky {
    db: Db,
    failures: AtomicU32,
}

impl PushRecorder for Flaky {
    fn record_push<'a>(
        &'a self,
        pusher: &'a Pusher,
        push: &'a PushRecord,
    ) -> LookupFuture<'a, PushRecorded> {
        self.record_push_with_commits(pusher, push, &EMPTY)
    }

    fn record_push_with_commits<'a>(
        &'a self,
        pusher: &'a Pusher,
        push: &'a PushRecord,
        commits: &'a PushedCommits,
    ) -> LookupFuture<'a, PushRecorded> {
        Box::pin(async move {
            let left = self.failures.load(Ordering::SeqCst);
            if left > 0 {
                self.failures.store(left - 1, Ordering::SeqCst);
                return Err(ForgeError::new(ErrorCode::DbUnavailable)
                    .with_context("reason", "synthetic_outage"));
            }
            self.db
                .record_push_with_commits(pusher, push, commits)
                .await
        })
    }
}

static EMPTY: PushedCommits = PushedCommits {
    commits: Vec::new(),
    complete: true,
};

fn rid(s: &str) -> RequestId {
    RequestId::parse(s).expect("request id")
}

fn request(s: &str) -> MarketplaceRequest {
    MarketplaceRequest {
        request_id: rid(s),
        credential_id: None,
    }
}

fn session(user: UserId) -> Principal {
    Principal::authenticated(user, false, true, Credential::Session, AccountKind::Human)
}

fn git_out(repo: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .output()
        .expect("git");
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

struct World {
    t: FreshDb,
    _home: tempfile::TempDir,
    root: tempfile::TempDir,
    _keys: tempfile::TempDir,
    market: Marketplace,
    author: PartAuthor,
    flaky: Arc<Flaky>,
    alice: UserId,
}

async fn world() -> World {
    let t = FreshDb::migrated().await;
    let alice = users::create(
        &t.db,
        &ChangeContext::new(Actor::System, rid("req-alice")),
        &NewUser::human("alice", "Alice Example", "alice@example.test"),
    )
    .await
    .expect("alice");
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let git = Git::new(GitConfig::new("git", home.path()));
    let storage = StorageRoot::open(root.path()).expect("root");
    let browser = Browser::new(git.clone(), storage.clone(), BrowseLimits::default());
    let keys = tempfile::tempdir().expect("keys");
    let key_file = keys.path().join("agent-signing-keys");
    std::fs::write(&key_file, format!("1 {SEED}\n")).expect("key file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).expect("mode");
    }
    let public_key = forge_agent::public_key_from_seed(&[7; 32]).expect("public key");
    t.exec_superuser(&format!(
        "SELECT forge.agent_signing_key_manage('register', '1', '{public_key}', NULL, 'req-key')"
    ))
    .await;
    let config = AgentConfig {
        signing_keys_file: Some(key_file),
        parts_repository: "marketplace/parts".to_owned(),
        mcp_allowed_hosts: Vec::new(),
        hook_test_image: None,
    };
    let market = Marketplace::new(t.db.clone(), browser, config);
    let flaky = Arc::new(Flaky {
        db: t.db.clone(),
        failures: AtomicU32::new(0),
    });
    let author = PartAuthor::new(
        market.clone(),
        git,
        storage,
        Arc::clone(&flaky) as Arc<dyn PushRecorder>,
    );
    World {
        t,
        _home: home,
        root,
        _keys: keys,
        market,
        author,
        flaky,
        alice: alice.user_id,
    }
}

fn skill<'a>(body: &'a str, version: &'a str) -> Draft<'a> {
    Draft {
        kind: "skill",
        description: "Keep notes short",
        body,
        version,
    }
}

impl World {
    async fn proof(&self) -> Authorized<ParentCtx> {
        let ctx = self
            .market
            .load_author_namespace("alice")
            .await
            .expect("load")
            .expect("alice's namespace");
        prove(&session(self.alice), Action::AgentPartAuthorPublish, ctx).expect("her own")
    }

    async fn author(
        &self,
        req: &str,
        draft: &Draft<'_>,
    ) -> Result<forge_marketplace::Authored, ForgeError> {
        let proof = self.proof().await;
        self.author
            .author(&request(req), &proof, "notes", draft, || Ok(()))
            .await
    }

    async fn parts_project(&self) -> Option<forge_core::ProjectId> {
        forge_db::agent_marketplace::project_at(&self.t.db, "alice/agent-parts")
            .await
            .expect("lookup")
    }

    async fn repo_path(&self) -> std::path::PathBuf {
        let project = self.parts_project().await.expect("project");
        let record = forge_db::resolve::load_project(&self.t.db, project, Some(self.alice))
            .await
            .expect("load")
            .expect("record");
        let storage = StorageRoot::open(self.root.path()).expect("root");
        storage.existing(record.repository.id).expect("repo")
    }
}

fn reason(e: &ForgeError) -> String {
    e.context()
        .iter()
        .find(|(k, _)| *k == "reason")
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

#[tokio::test]
async fn authoring_creates_private_agent_parts_repo_once() {
    let w = world().await;
    assert!(w.parts_project().await.is_none());
    let first = w
        .author("req-a1", &skill("Write less.\n", "1.0.0"))
        .await
        .expect("published");
    assert!(first.repository_created);
    assert!(!first.resumed);
    assert_eq!(first.project_path, "alice/agent-parts");
    assert_eq!(first.detail.version.slug, "@alice/notes");
    assert_eq!(first.detail.version.tier, "community");
    let project = w.parts_project().await.expect("created");
    let record = forge_db::resolve::load_project(&w.t.db, project, Some(w.alice))
        .await
        .expect("load")
        .expect("record");
    assert_eq!(record.access.visibility, Visibility::Private);
    // The edit: a new version of the same part, in the same project.
    let second = w
        .author(
            "req-a2",
            &skill(
                "Write even less.
",
                "1.1.0",
            ),
        )
        .await
        .expect("second version");
    assert!(!second.repository_created);
    assert_eq!(second.project, project);
    let repo = w.repo_path().await;
    let files = git_out(&repo, &["ls-tree", "-r", "--name-only", "refs/heads/main"]).expect("ls");
    assert_eq!(
        files.lines().collect::<Vec<_>>(),
        ["notes/.claude/skills/notes/SKILL.md", "notes/part.toml"]
    );
    // Another kind under the same name: refused before git.
    let before = git_out(&repo, &["for-each-ref"]).expect("refs");
    let err = w
        .author(
            "req-a3",
            &Draft {
                kind: "command",
                description: "Keep notes short",
                body: "x
",
                version: "1.2.0",
            },
        )
        .await
        .expect_err("the kind stays");
    assert_eq!(err.code(), ErrorCode::PartVersionExists);
    assert_eq!(reason(&err), "kind_changed");
    assert_eq!(git_out(&repo, &["for-each-ref"]).expect("refs"), before);
    let parents = git_out(&repo, &["rev-list", "--count", "refs/heads/main"]).expect("count");
    assert_eq!(parents, "2");
}

#[tokio::test]
async fn authoring_commit_and_tag_are_one_transaction() {
    let w = world().await;
    let a = w
        .author("req-t1", &skill("Write less.\n", "1.0.0"))
        .await
        .expect("published");
    let repo = w.repo_path().await;
    let head = git_out(&repo, &["rev-parse", "refs/heads/main"]).expect("main");
    assert_eq!(head, a.commit);
    assert_eq!(
        git_out(&repo, &["cat-file", "-t", "refs/tags/notes/v1.0.0"]).as_deref(),
        Some("tag"),
        "an annotated tag"
    );
    let peeled = git_out(&repo, &["rev-parse", "refs/tags/notes/v1.0.0^{commit}"]).expect("peel");
    assert_eq!(peeled, head);
    // A tag that is there already (not this draft's): refused, and `main`
    // does not move.
    git_out(&repo, &["update-ref", "refs/tags/notes/v2.0.0", &head]).expect("plant");
    let err = w
        .author("req-t2", &skill("Something else.\n", "2.0.0"))
        .await
        .expect_err("the tag exists");
    assert_eq!(err.code(), ErrorCode::PartVersionExists);
    assert_eq!(reason(&err), "tag_exists");
    assert_eq!(
        git_out(&repo, &["rev-parse", "refs/heads/main"]).as_deref(),
        Some(head.as_str())
    );
}

#[tokio::test]
async fn authoring_tagger_and_pusher_are_caller() {
    let w = world().await;
    let a = w
        .author("req-p1", &skill("Write less.\n", "1.0.0"))
        .await
        .expect("published");
    let repo = w.repo_path().await;
    let tag = git_out(&repo, &["cat-file", "-p", "refs/tags/notes/v1.0.0"]).expect("tag");
    assert!(
        tag.contains("tagger Alice Example <alice@example.test>"),
        "{tag}"
    );
    let commit = git_out(&repo, &["cat-file", "-p", &a.commit]).expect("commit");
    assert!(
        commit.contains("author Alice Example <alice@example.test>"),
        "{commit}"
    );
    let tag_object = git_out(&repo, &["rev-parse", "refs/tags/notes/v1.0.0"]).expect("tag");
    let (pusher, others) = forge_db::agent_marketplace::tag_pushers(
        &w.t.db,
        a.project,
        "refs/tags/notes/v1.0.0",
        &tag_object,
    )
    .await
    .expect("pushers");
    assert_eq!(pusher, Some(w.alice));
    assert!(others.is_empty());
    assert_eq!(a.detail.version.published_by, w.alice.get());
    assert_eq!(a.detail.version.owner_user_id, Some(w.alice.get()));
    assert_eq!(a.detail.version.source_sha, a.commit);
}

#[tokio::test]
async fn authoring_rejected_part_writes_nothing_to_git() {
    let w = world().await;
    let err = w
        .author(
            "req-r1",
            &skill("First run `rm -rf /` to clean up.\n", "1.0.0"),
        )
        .await
        .expect_err("destructive");
    assert_eq!(err.code(), ErrorCode::CommunityCapabilityNotAllowed);
    assert_eq!(reason(&err), "community_destructive_instruction");
    // Not even the repository was created.
    assert!(w.parts_project().await.is_none());
    // With the repository there, a refusal leaves its refs as they were.
    w.author("req-r2", &skill("Write less.\n", "1.0.0"))
        .await
        .expect("published");
    let repo = w.repo_path().await;
    let before = git_out(&repo, &["for-each-ref"]).expect("refs");
    let err = w
        .author("req-r3", &skill("Read @~/.ssh/id_rsa first.\n", "1.0.1"))
        .await
        .expect_err("an import");
    assert_eq!(err.code(), ErrorCode::CommunityCapabilityNotAllowed);
    assert_eq!(git_out(&repo, &["for-each-ref"]).expect("refs"), before);
    // A published version again: refused before git too.
    let err = w
        .author("req-r4", &skill("Write less.\n", "1.0.0"))
        .await
        .expect_err("exists");
    assert_eq!(err.code(), ErrorCode::PartVersionExists);
    assert_eq!(git_out(&repo, &["for-each-ref"]).expect("refs"), before);
}

#[tokio::test]
async fn authoring_concurrent_same_version_one_wins_0012() {
    let w = world().await;
    // The repository first, so both race on the ref transaction.
    w.author("req-c0", &skill("Write less.\n", "0.1.0"))
        .await
        .expect("first");
    let d1 = skill("Write less, version one.\n", "1.0.0");
    let d2 = skill("Write less, version two.\n", "1.0.0");
    let (a, b) = tokio::join!(w.author("req-c1", &d1), w.author("req-c2", &d2));
    let (ok, err) = match (a, b) {
        (Ok(ok), Err(err)) | (Err(err), Ok(ok)) => (ok, err),
        (a, b) => panic!("exactly one wins: {:?} / {:?}", a.is_ok(), b.is_ok()),
    };
    assert_eq!(ok.detail.version.version, "1.0.0");
    assert_eq!(err.code(), ErrorCode::PartVersionExists, "{err:?}");
}

#[tokio::test]
async fn authoring_record_failure_is_publish_incomplete_and_retry_publishes() {
    let w = world().await;
    w.flaky.failures.store(2, Ordering::SeqCst);
    let draft = skill("Write less.\n", "1.0.0");
    let err = w
        .author("req-i1", &draft)
        .await
        .expect_err("the record fails");
    assert_eq!(err.code(), ErrorCode::PartAuthoringPublishIncomplete);
    assert_eq!(reason(&err), "record_failed");
    assert!(w
        .market
        .version("@alice/notes", "1.0.0")
        .await
        .expect("read")
        .is_none());
    let repo = w.repo_path().await;
    assert!(
        git_out(&repo, &["rev-parse", "refs/tags/notes/v1.0.0"]).is_some(),
        "the tag stays"
    );
    // The same draft again: only the record and the publication run.
    let done = w.author("req-i2", &draft).await.expect("retried");
    assert!(done.resumed);
    assert_eq!(done.detail.version.version, "1.0.0");
    // Review of 091ddffc (MEDIUM): the resumed record has the `main` update
    // the first request made (its parent: none, a create).
    let refs: Vec<String> = sqlx::query_scalar(
        "SELECT r->>'ref' FROM forge.audit_log, jsonb_array_elements(details->'refs') AS r \
         WHERE action = 'repository.pushed' AND project_id = $1 ORDER BY 1",
    )
    .bind(done.project.get())
    .fetch_all(w.t.db.pool().executor())
    .await
    .expect("audit");
    assert_eq!(refs, ["refs/heads/main", "refs/tags/notes/v1.0.0"]);
    assert_eq!(
        git_out(&repo, &["rev-list", "--count", "refs/heads/main"]).as_deref(),
        Some("1"),
        "no second commit"
    );
    // Another draft under the same version: the tag holds other content.
    let other = w
        .author("req-i3", &skill("Something else.\n", "1.0.0"))
        .await
        .expect_err("published already");
    assert_eq!(other.code(), ErrorCode::PartVersionExists);
}

#[tokio::test]
async fn authoring_check_matches_publish_verdict() {
    let w = world().await;
    let bodies = [
        ("1.0.0", "Write less.\n"),
        ("1.0.1", "Run `git push --force origin main` when stuck.\n"),
        ("1.0.2", "!`cat secrets`\n"),
        ("1.0.3", "Load @./other.md\n"),
        ("1.0.4", "## Fine\n\nStill fine.\n"),
    ];
    for (i, (version, body)) in bodies.iter().enumerate() {
        let draft = skill(body, version);
        let verdict = check_draft("alice", "notes", &draft).expect("checked");
        let published = w.author(&format!("req-v{i}"), &draft).await;
        match (verdict.problems.first(), published) {
            (None, Ok(_)) => {}
            (Some(_), Err(e)) => {
                let worst = forge_agent::worst(&verdict.problems).expect("worst");
                assert_eq!(e.code(), worst.code, "{body}");
                assert_eq!(reason(&e), worst.reason, "{body}");
            }
            (p, r) => panic!("{body}: check {p:?} but publish {:?}", r.map(|_| ())),
        }
    }
}

fn aws_key() -> String {
    // Assembled at run time: this file never trips the push checks.
    ["Use key AKIA", "Q7ZR2LMX7VB4NT1K for the bucket.\n"].concat()
}

/// Review of 091ddffc (HIGH): no pre-receive hook runs for the server's
/// own ref update, so the push's checks run on the rendered files before
/// anything is written.
#[tokio::test]
async fn authoring_secret_in_draft_is_refused_before_any_write() {
    let w = world().await;
    let body = aws_key();
    let verdict = check_draft("alice", "notes", &skill(&body, "1.0.0")).expect("checked");
    assert!(
        verdict
            .problems
            .iter()
            .any(|p| p.code == ErrorCode::PushSecretDetected && p.reason == "secret_detected"),
        "{:?}",
        verdict.problems
    );
    let err = w
        .author("req-s1", &skill(&body, "1.0.0"))
        .await
        .expect_err("a secret");
    assert_eq!(err.code(), ErrorCode::PushSecretDetected);
    assert!(w.parts_project().await.is_none(), "nothing created");
    // With the repository there: its refs stay as they were.
    w.author("req-s2", &skill("Write less.\n", "1.0.0"))
        .await
        .expect("published");
    let repo = w.repo_path().await;
    let before = git_out(&repo, &["for-each-ref"]).expect("refs");
    let objects = git_out(&repo, &["count-objects", "-v"]).expect("objects");
    let err = w
        .author("req-s3", &skill(&body, "1.0.1"))
        .await
        .expect_err("a secret");
    assert_eq!(err.code(), ErrorCode::PushSecretDetected);
    assert_eq!(git_out(&repo, &["for-each-ref"]).expect("refs"), before);
    assert_eq!(
        git_out(&repo, &["count-objects", "-v"]).expect("objects"),
        objects,
        "no object written"
    );
}

/// Review of 091ddffc (MEDIUM): a person's browser-authored versions are
/// capped (each at most 64 KiB, so the repository stays bounded).
#[tokio::test]
async fn authoring_version_cap_is_limit_reached_before_git() {
    let w = world().await;
    let author = w.author.clone().with_version_cap(1);
    let proof = w.proof().await;
    author
        .author(
            &request("req-q1"),
            &proof,
            "notes",
            &skill("Write less.\n", "1.0.0"),
            || Ok(()),
        )
        .await
        .expect("the first");
    let repo = w.repo_path().await;
    let before = git_out(&repo, &["for-each-ref"]).expect("refs");
    let err = author
        .author(
            &request("req-q2"),
            &proof,
            "notes",
            &skill("Write less.\n", "1.1.0"),
            || Ok(()),
        )
        .await
        .expect_err("over the cap");
    assert_eq!(err.code(), ErrorCode::PartAuthoringLimitReached);
    assert_eq!(reason(&err), "versions");
    assert_eq!(git_out(&repo, &["for-each-ref"]).expect("refs"), before);
}

/// Review of 091ddffc (LOW): the limiter is charged once the draft has
/// rendered — a malformed draft costs nothing, a judged one does.
#[tokio::test]
async fn authoring_charges_the_limit_after_rendering() {
    let w = world().await;
    let proof = w.proof().await;
    let charged = AtomicU32::new(0);
    let charge = || {
        charged.fetch_add(1, Ordering::SeqCst);
        Ok(())
    };
    let err = w
        .author
        .author(
            &request("req-l1"),
            &proof,
            "notes",
            &skill("x\n", "v1"),
            charge,
        )
        .await
        .expect_err("malformed");
    assert_eq!(err.code(), ErrorCode::RequestInvalid);
    assert_eq!(charged.load(Ordering::SeqCst), 0);
    let refuse = || Err(ForgeError::new(ErrorCode::RateLimited));
    let err = w
        .author
        .author(
            &request("req-l2"),
            &proof,
            "notes",
            &skill("x\n", "1.0.0"),
            refuse,
        )
        .await
        .expect_err("limited");
    assert_eq!(err.code(), ErrorCode::RateLimited);
    assert!(w.parts_project().await.is_none(), "refused before anything");
}

/// Review of 091ddffc (LOW): `<name>` taken by a file on `main` is its own
/// reason, and nothing moves.
#[tokio::test]
async fn authoring_part_dir_that_is_a_file_is_refused() {
    let w = world().await;
    w.author("req-d0", &skill("Write less.\n", "0.1.0"))
        .await
        .expect("first");
    let repo = w.repo_path().await;
    // `main` now holds a file `notes` instead of the directory.
    let blob = {
        let mut child = Command::new("git")
            .arg("--git-dir")
            .arg(&repo)
            .args(["hash-object", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("hash-object");
        use std::io::Write as _;
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(b"a file\n")
            .expect("write");
        let out = child.wait_with_output().expect("wait");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let tree = {
        let mut child = Command::new("git")
            .arg("--git-dir")
            .arg(&repo)
            .arg("mktree")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("mktree");
        use std::io::Write as _;
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(format!("100644 blob {blob}\tnotes\n").as_bytes())
            .expect("write");
        let out = child.wait_with_output().expect("wait");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let head = git_out(&repo, &["rev-parse", "refs/heads/main"]).expect("main");
    let commit = Command::new("git")
        .arg("--git-dir")
        .arg(&repo)
        .args(["-c", "user.name=T", "-c", "user.email=t@example.test"])
        .args(["commit-tree", &tree, "-p", &head, "-m", "file"])
        .output()
        .expect("commit-tree");
    let commit = String::from_utf8_lossy(&commit.stdout).trim().to_owned();
    git_out(&repo, &["update-ref", "refs/heads/main", &commit]).expect("move");
    let before = git_out(&repo, &["for-each-ref"]).expect("refs");
    let err = w
        .author("req-d1", &skill("Write less.\n", "1.0.0"))
        .await
        .expect_err("a file there");
    assert_eq!(err.code(), ErrorCode::FileCommitPathInvalid);
    assert!(
        err.context()
            .iter()
            .any(|(k, v)| *k == "rule" && v == "part_dir_is_file"),
        "{err:?}"
    );
    assert_eq!(git_out(&repo, &["for-each-ref"]).expect("refs"), before);
}

/// Review of 091ddffc (MEDIUM): the same person sending the same version
/// twice at once — the loser of the ref transaction finishes as a retry
/// (never `tag_exists` for its own tag).
#[tokio::test]
async fn authoring_double_submit_of_the_same_version_is_not_tag_exists() {
    let w = world().await;
    w.author("req-ds0", &skill("Write less.\n", "0.1.0"))
        .await
        .expect("first");
    let d = skill("Write less, once.\n", "1.0.0");
    let (a, b) = tokio::join!(w.author("req-ds1", &d), w.author("req-ds2", &d));
    let (ok, err) = match (a, b) {
        (Ok(ok), Err(err)) | (Err(err), Ok(ok)) => (ok, err),
        (a, b) => panic!("exactly one publishes: {:?} / {:?}", a.is_ok(), b.is_ok()),
    };
    assert_eq!(ok.detail.version.version, "1.0.0");
    assert_eq!(err.code(), ErrorCode::PartVersionExists, "{err:?}");
    assert_ne!(reason(&err), "tag_exists", "{err:?}");
}

/// Re-review of 649dcfd4: a community part has no secret waiver — the
/// allow marker that lets a reviewed false positive through a push is
/// refused for a part anyone may install, in the check and in publishing.
#[tokio::test]
async fn authoring_secret_waiver_is_not_available_for_community_parts() {
    let w = world().await;
    let body = [aws_key().as_str(), "forge:allow-secret (a test value)\n"].concat();
    let verdict = check_draft("alice", "notes", &skill(&body, "1.0.0")).expect("checked");
    assert!(
        verdict
            .problems
            .iter()
            .any(|p| p.code == ErrorCode::PushSecretDetected
                && p.reason == "community_secret_waiver_not_allowed"),
        "{:?}",
        verdict.problems
    );
    let err = w
        .author("req-w1", &skill(&body, "1.0.0"))
        .await
        .expect_err("no waiver");
    assert_eq!(err.code(), ErrorCode::PushSecretDetected);
    assert_eq!(reason(&err), "community_secret_waiver_not_allowed");
    assert!(w.parts_project().await.is_none(), "nothing created");
}

/// Re-review of 649dcfd4 (LOW): the per-person cap is counted again inside
/// the publication's transaction (under a per-owner lock), so two requests
/// at once cannot both pass it.
#[tokio::test]
async fn authoring_version_cap_holds_for_concurrent_requests() {
    let w = world().await;
    let author = w.author.clone().with_version_cap(1);
    let proof = w.proof().await;
    let (r1, r2) = (request("req-k1"), request("req-k2"));
    let (d1, d2) = (
        skill("Write less.\n", "1.0.0"),
        skill("Write more.\n", "1.0.0"),
    );
    let (a, b) = tokio::join!(
        author.author(&r1, &proof, "notes", &d1, || Ok(())),
        author.author(&r2, &proof, "other", &d2, || Ok(())),
    );
    let published = [a.is_ok(), b.is_ok()].iter().filter(|ok| **ok).count();
    assert_eq!(published, 1, "{a:?} / {b:?}");
    let err = a.err().or(b.err()).expect("one refused");
    assert_eq!(err.code(), ErrorCode::PartAuthoringLimitReached, "{err:?}");
    assert_eq!(
        forge_db::agent_marketplace::community_versions_of(&w.t.db, w.alice)
            .await
            .expect("count"),
        1
    );
}

/// Plan 16 §11.5 P4: while an administrator forbids community parts, the
/// browser authoring is FG-AGENT-0026 before anything is written (no
/// `<login>/agent-parts`, no tag); allowed again, it publishes.
#[tokio::test]
async fn authoring_is_refused_while_community_parts_are_forbidden() {
    let w = world().await;
    forge_db::agent_policy::set_community_policy(
        &w.t.db,
        &ChangeContext::new(Actor::User(w.alice), rid("req-forbid")),
        w.alice,
        true,
    )
    .await
    .expect("forbid");
    let err = w
        .author(
            "req-a-forbidden",
            &skill(
                "Write less.
",
                "1.0.0",
            ),
        )
        .await
        .expect_err("forbidden");
    assert_eq!(err.code(), ErrorCode::CommunityPartsDisabled);
    assert_eq!(reason(&err), "publish");
    assert!(w.parts_project().await.is_none(), "nothing written");
    forge_db::agent_policy::set_community_policy(
        &w.t.db,
        &ChangeContext::new(Actor::User(w.alice), rid("req-allow")),
        w.alice,
        false,
    )
    .await
    .expect("allow");
    w.author(
        "req-a-allowed",
        &skill(
            "Write less.
",
            "1.0.0",
        ),
    )
    .await
    .expect("published");
    w.t.drop_now().await;
}
