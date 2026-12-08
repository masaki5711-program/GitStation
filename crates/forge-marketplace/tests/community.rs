#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)] // tests may fail loudly
//! Plan 16 §10.1 B4 (ADR-0032 Amendment B2–B4) against a migrated database
//! and a real bare repository: a person publishes a community part
//! (`@<username>/<name>`) alone from a project they maintain — Markdown
//! only, signed with the community tier, no pipeline — and only they (or
//! an administrator) revoke it. Synthetic users, keys and parts only.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use forge_auth::{prove, AccountKind, Action, CommunityPartCtx, Credential, Principal};
use forge_core::config::AgentConfig;
use forge_core::{RequestId, UserId, Visibility};
use forge_db::change::{Actor, ChangeContext};
use forge_db::groups::{self, NewGroup};
use forge_db::projects::{self, CreatedProject, NewProject};
use forge_db::test_support::{assert_reason, FreshDb};
use forge_db::users::{self, NewUser};
use forge_errors::ErrorCode;
use forge_git::browse::{BrowseLimits, Browser};
use forge_git::{Git, GitConfig, StorageRoot};
use forge_marketplace::{Marketplace, MarketplaceRequest};

/// A synthetic Ed25519 seed (never a real key).
const SEED: &str = "0707070707070707070707070707070707070707070707070707070707070707";
const SLUG: &str = "@alice/notes";
const PROJECT: &str = "alice-team/notes";

const SKILL: &str =
    "---\nname: notes\ndescription: Keep notes short\n---\n# Notes\n\nWrite less.\n";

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

fn rid(s: &str) -> RequestId {
    RequestId::parse(s).expect("request id")
}

fn system(s: &str) -> ChangeContext {
    ChangeContext::new(Actor::System, rid(s))
}

fn request(s: &str) -> MarketplaceRequest {
    MarketplaceRequest {
        request_id: rid(s),
        credential_id: None,
    }
}

fn session(user: UserId, admin: bool) -> Principal {
    Principal::authenticated(user, admin, true, Credential::Session, AccountKind::Human)
}

struct World {
    t: FreshDb,
    _home: tempfile::TempDir,
    _root: tempfile::TempDir,
    _keys: tempfile::TempDir,
    browser: Browser,
    market: Marketplace,
    alice: UserId,
    bob: UserId,
    group: forge_core::GroupId,
    project: CreatedProject,
    path: PathBuf,
}

async fn world() -> World {
    let t = FreshDb::migrated().await;
    let alice = users::create(
        &t.db,
        &system("req-alice"),
        &NewUser::human("alice", "alice", "alice@example.test"),
    )
    .await
    .expect("alice");
    let bob = users::create(
        &t.db,
        &system("req-bob"),
        &NewUser::human("bob", "bob", "bob@example.test"),
    )
    .await
    .expect("bob");
    // alice's own project (she owns the group); bob is a Maintainer there.
    let group = groups::create(
        &t.db,
        &system("req-group"),
        &NewGroup {
            segment: "alice-team".to_owned(),
            parent: None,
            display_name: "alice-team".to_owned(),
            description: String::new(),
            owner: alice.user_id,
            visibility: Visibility::Internal,
        },
    )
    .await
    .expect("group");
    groups::add_member(
        &t.db,
        &system("req-bob-member"),
        group.group_id,
        bob.user_id,
        forge_auth::Role::Maintainer,
    )
    .await
    .expect("bob a Maintainer");
    let project = projects::create(
        &t.db,
        &system("req-project"),
        &NewProject::new("notes", group.namespace_id, "notes", alice.user_id),
    )
    .await
    .expect("project");
    let _ready =
        forge_db::repositories::mark_ready(&t.db, &system("req-ready"), project.repository_id)
            .await
            .expect("ready");
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let git = Git::new(GitConfig::new("git", home.path()));
    let storage = StorageRoot::open(root.path()).expect("root");
    let path = storage
        .init_bare(&git, project.repository_id, uuid::Uuid::new_v4(), None)
        .await
        .expect("init");
    let browser = Browser::new(git, storage, BrowseLimits::default());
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
        // No marketplace/parts project: the community tier needs none.
        parts_repository: "marketplace/parts".to_owned(),
        mcp_allowed_hosts: Vec::new(),
        hook_test_image: None,
    };
    let market = Marketplace::new(t.db.clone(), browser.clone(), config);
    World {
        t,
        _home: home,
        _root: root,
        _keys: keys,
        browser,
        market,
        alice: alice.user_id,
        bob: bob.user_id,
        group: group.group_id,
        project,
        path,
    }
}

impl World {
    fn tree(&self, entries: &[(&str, &str, &str)]) -> String {
        let listing: String = entries
            .iter()
            .map(|(mode, kind_oid, name)| {
                let (kind, oid) = kind_oid.split_once(' ').expect("kind oid");
                format!("{mode} {kind} {oid}\t{name}\n")
            })
            .collect();
        plumb(&self.path, &["mktree"], Some(listing.as_bytes()))
    }

    fn blob(&self, content: &str) -> String {
        plumb(
            &self.path,
            &["hash-object", "-w", "--stdin"],
            Some(content.as_bytes()),
        )
    }

    /// A commit whose `notes/` holds the skill part `slug`@`version`
    /// declaring `capabilities`, with `body` as `SKILL.md`; tagged
    /// `notes/v<version>` and pushed by alice.
    async fn tagged(&self, slug: &str, version: &str, body: &str, capabilities: &str) -> String {
        self.tagged_by(self.alice, slug, version, body, capabilities)
            .await
    }

    /// As [`Self::tagged`], pushed by `pusher`.
    async fn tagged_by(
        &self,
        pusher: UserId,
        slug: &str,
        version: &str,
        body: &str,
        capabilities: &str,
    ) -> String {
        let manifest = self.blob(&format!(
            "slug = \"{slug}\"
kind = \"skill\"
version = \"{version}\"
capabilities = [{capabilities}]
files = [\".claude/skills/notes/SKILL.md\"]
"
        ));
        let skill = self.blob(body);
        let notes = self.tree(&[("100644", &format!("blob {skill}"), "SKILL.md")]);
        let skills = self.tree(&[("040000", &format!("tree {notes}"), "notes")]);
        let claude = self.tree(&[("040000", &format!("tree {skills}"), "skills")]);
        let part = self.tree(&[
            ("040000", &format!("tree {claude}"), ".claude"),
            ("100644", &format!("blob {manifest}"), "part.toml"),
        ]);
        let root = self.tree(&[("040000", &format!("tree {part}"), "notes")]);
        let message = format!("synthetic {version}");
        let sha = plumb(&self.path, &["commit-tree", &root, "-m", &message], None);
        plumb(&self.path, &["update-ref", "refs/heads/main", &sha], None);
        let tag = format!("notes/v{version}");
        plumb(
            &self.path,
            &["update-ref", &format!("refs/tags/{tag}"), &sha],
            None,
        );
        self.browser.invalidate(self.project.repository_id);
        let project = self.project.project_id.get();
        self.t
            .exec_superuser(&format!(
                "INSERT INTO forge.audit_log (actor_kind, actor_user_id, action, outcome, \
                 resource_type, resource_id, project_id, request_id, details) VALUES ('user', {}, \
                 'repository.pushed', 'succeeded', 'project', {project}, {project}, 'req-push-{version}', \
                 '{{\"refs\": [{{\"ref\": \"refs/tags/{tag}\", \"new\": \"{sha}\", \"kind\": \"create\"}}]}}')",
                pusher.get()
            ))
            .await;
        sha
    }

    async fn load(&self, who: UserId, slug: &str, version: &str) -> CommunityPartCtx {
        self.market
            .load_for_community_publish(
                slug,
                PROJECT,
                &format!("notes/v{version}"),
                None,
                Some(who),
            )
            .await
            .expect("load")
            .expect("tag found")
    }
}

fn ring() -> forge_agent::KeyRing {
    forge_agent::KeyRing::parse(
        format!(
            "{{\"keys\":[{{\"kid\":\"1\",\"public_key\":\"{}\"}}]}}",
            forge_agent::public_key_from_seed(&[7; 32]).expect("pk")
        )
        .as_bytes(),
    )
    .expect("ring")
}

/// The owner publishes alone, without a pipeline or a hook test: the
/// version is community, owned, signed with the community statement.
#[tokio::test]
async fn community_publish_succeeds_for_the_owner_alone() {
    let w = world().await;
    let sha = w.tagged(SLUG, "1.0.0", SKILL, "").await;
    let ctx = w.load(w.alice, SLUG, "1.0.0").await;
    let proof = prove(
        &session(w.alice, false),
        Action::AgentPartPublishCommunity,
        ctx,
    )
    .expect("alice publishes her own part");
    let published = w
        .market
        .publish_community(&request("req-pub-1"), &proof)
        .await
        .expect("published");
    let v = &published.version;
    assert_eq!(v.slug, SLUG);
    assert_eq!(v.source_sha, sha);
    assert_eq!(v.tier, "community");
    assert_eq!(v.owner_user_id, Some(w.alice.get()));
    assert_eq!(v.ci_pipeline_id, None);
    assert_eq!(v.tag, "notes/v1.0.0");
    let digest = forge_agent::Digest::parse(&v.digest).expect("digest");
    forge_agent::verify_part_signature(
        &ring(),
        "1",
        &digest,
        forge_agent::Tier::Community,
        &v.signature,
    )
    .expect("verifies as community");
    assert!(forge_agent::verify_part_signature(
        &ring(),
        "1",
        &digest,
        forge_agent::Tier::Official,
        &v.signature
    )
    .is_err());

    // The same version again: FG-AGENT-0012.
    let again = prove(
        &session(w.alice, false),
        Action::AgentPartPublishCommunity,
        w.load(w.alice, SLUG, "1.0.0").await,
    )
    .expect("allowed");
    let err = w
        .market
        .publish_community(&request("req-pub-2"), &again)
        .await
        .expect_err("exists");
    assert_eq!(err.code(), ErrorCode::PartVersionExists);
}

/// Plan 16 §11.5 P4 (FG-AGENT-0026's test): while an administrator
/// forbids community parts, a community publication is refused and nothing
/// is written; allowed again, the same tag publishes.
#[tokio::test]
async fn community_publish_is_refused_while_forbidden() {
    let w = world().await;
    w.tagged(SLUG, "1.0.0", SKILL, "").await;
    forge_db::agent_policy::set_community_policy(
        &w.t.db,
        &ChangeContext::new(Actor::User(w.bob), rid("req-forbid")),
        w.bob,
        true,
    )
    .await
    .expect("forbid");
    let proof = prove(
        &session(w.alice, false),
        Action::AgentPartPublishCommunity,
        w.load(w.alice, SLUG, "1.0.0").await,
    )
    .expect("authorized: the policy is the publication's own rule");
    let err = w
        .market
        .publish_community(&request("req-pub-forbidden"), &proof)
        .await
        .expect_err("forbidden");
    assert_reason(&err, ErrorCode::CommunityPartsDisabled, "publish");
    assert!(forge_db::agent_marketplace::version(&w.t.db, SLUG, "1.0.0")
        .await
        .expect("read")
        .is_none());
    forge_db::agent_policy::set_community_policy(
        &w.t.db,
        &ChangeContext::new(Actor::User(w.bob), rid("req-allow")),
        w.bob,
        false,
    )
    .await
    .expect("allow");
    w.market
        .publish_community(&request("req-pub-allowed"), &proof)
        .await
        .expect("published");
    w.t.drop_now().await;
}

/// Anything but plain Markdown is the official tier's: FG-AGENT-0018, and
/// nothing is written.
#[tokio::test]
async fn community_publish_refuses_capabilities_and_front_matter_hooks() {
    let w = world().await;
    w.tagged(SLUG, "1.0.0", SKILL, "\"exec\"").await;
    let proof = prove(
        &session(w.alice, false),
        Action::AgentPartPublishCommunity,
        w.load(w.alice, SLUG, "1.0.0").await,
    )
    .expect("allowed");
    let err = w
        .market
        .publish_community(&request("req-pub-1"), &proof)
        .await
        .expect_err("capability");
    assert_eq!(
        err.code(),
        ErrorCode::CommunityCapabilityNotAllowed,
        "{err:?}"
    );

    let hooked = "---\nname: notes\nmodel: opus\n---\n# Notes\n";
    w.tagged(SLUG, "1.1.0", hooked, "").await;
    let proof = prove(
        &session(w.alice, false),
        Action::AgentPartPublishCommunity,
        w.load(w.alice, SLUG, "1.1.0").await,
    )
    .expect("allowed");
    let err = w
        .market
        .publish_community(&request("req-pub-2"), &proof)
        .await
        .expect_err("front matter");
    assert_reason(
        &err,
        ErrorCode::CommunityCapabilityNotAllowed,
        "community_front_matter_not_allowed",
    );
    assert!(w.market.part(SLUG).await.expect("read").is_none());
}

/// The slug's namespace decides who publishes: bob (a Maintainer of the
/// project) cannot publish into alice's namespace (404), nor a plain
/// (official) slug through the community route.
#[tokio::test]
async fn another_namespace_is_not_found() {
    let w = world().await;
    w.tagged(SLUG, "1.0.0", SKILL, "").await;
    let ctx = w.load(w.bob, SLUG, "1.0.0").await;
    let err = prove(
        &session(w.bob, true),
        Action::AgentPartPublishCommunity,
        ctx,
    )
    .expect_err("foreign namespace");
    assert_eq!(err.code(), ErrorCode::NotFound);

    let err = w
        .market
        .load_for_community_publish("notes", PROJECT, "notes/v1.0.0", None, Some(w.alice))
        .await
        .expect_err("plain slug");
    assert_reason(
        &err,
        ErrorCode::PartManifestInvalid,
        "community_slug_not_namespaced",
    );
}

/// A community version is revoked by its owner or an administrator only,
/// through the community route; the official revoke never sees it.
#[tokio::test]
async fn community_revoke_is_the_owners() {
    let w = world().await;
    w.tagged(SLUG, "1.0.0", SKILL, "").await;
    let proof = prove(
        &session(w.alice, false),
        Action::AgentPartPublishCommunity,
        w.load(w.alice, SLUG, "1.0.0").await,
    )
    .expect("allowed");
    w.market
        .publish_community(&request("req-pub-1"), &proof)
        .await
        .expect("published");

    assert!(w
        .market
        .load_version(SLUG, "1.0.0", Some(w.alice))
        .await
        .expect("load")
        .is_none());

    let ctx = w
        .market
        .load_community_version(SLUG, "1.0.0")
        .await
        .expect("load")
        .expect("found");
    let err = prove(
        &session(w.bob, false),
        Action::AgentPartRevokeCommunity,
        ctx.clone(),
    )
    .expect_err("bob");
    assert_eq!(err.code(), ErrorCode::NotFound);
    let proof = prove(
        &session(w.alice, false),
        Action::AgentPartRevokeCommunity,
        ctx,
    )
    .expect("alice");
    let revoked = w
        .market
        .revoke_community(&request("req-rev-1"), &proof, "superseded")
        .await
        .expect("revoked");
    assert_eq!(revoked.version.state, "revoked");
}

/// Review c9ac0364: only a tag the owner pushed themselves is published —
/// a tag a Developer of the project pushed is refused before anything is
/// read or signed (FG-AUTH-0003 tag_pusher_not_owner).
#[tokio::test]
async fn a_tag_another_person_pushed_is_not_published() {
    let w = world().await;
    let dave = users::create(
        &w.t.db,
        &system("req-dave"),
        &NewUser::human("dave", "dave", "dave@example.test"),
    )
    .await
    .expect("dave")
    .user_id;
    groups::add_member(
        &w.t.db,
        &system("req-dave-member"),
        w.group,
        dave,
        forge_auth::Role::Developer,
    )
    .await
    .expect("dave a Developer");
    w.tagged_by(dave, SLUG, "1.0.0", SKILL, "").await;
    let ctx = w.load(w.alice, SLUG, "1.0.0").await;
    assert_eq!(ctx.view().tag_pusher, Some(dave));
    let err = prove(
        &session(w.alice, false),
        Action::AgentPartPublishCommunity,
        ctx,
    )
    .expect_err("pushed by another person");
    assert_reason(&err, ErrorCode::Forbidden, "tag_pusher_not_owner");
    assert!(w.market.part(SLUG).await.expect("read").is_none());
}

/// Review c9ac0364: an administrator has no bypass — without their own
/// Maintainer role on the project the loader pins nothing and
/// `authorize()` refuses (403, never a 500).
#[tokio::test]
async fn an_administrator_without_a_role_is_refused_not_failed() {
    let w = world().await;
    let erin = users::create(
        &w.t.db,
        &system("req-erin"),
        &NewUser::human("erin", "erin", "erin@example.test"),
    )
    .await
    .expect("erin")
    .user_id;
    let slug = "@erin/notes";
    w.tagged_by(erin, slug, "1.0.0", SKILL, "").await;
    let ctx = w.load(erin, slug, "1.0.0").await;
    assert!(ctx.target().source_sha.is_empty(), "nothing pinned");
    let err = prove(&session(erin, true), Action::AgentPartPublishCommunity, ctx)
        .expect_err("no role of her own");
    assert_eq!(err.code(), ErrorCode::Forbidden);
}

/// Review c9ac0364: reserved namespaces are nobody's.
#[tokio::test]
async fn a_reserved_namespace_is_refused() {
    let w = world().await;
    for ns in ["forge", "admin", "official", "gitstation", "system"] {
        let err = w
            .market
            .load_for_community_publish(
                &format!("@{ns}/notes"),
                PROJECT,
                "notes/v1.0.0",
                None,
                Some(w.alice),
            )
            .await
            .expect_err("reserved");
        assert_reason(
            &err,
            ErrorCode::PartManifestInvalid,
            "community_namespace_reserved",
        );
    }
}

/// Review c9ac0364: a concurrent second publication of the same version
/// meets the unique (part, version) index — 23505 is FG-AGENT-0012, never
/// an internal error.
#[tokio::test]
async fn a_concurrent_duplicate_version_is_version_exists() {
    let w = world().await;
    w.tagged(SLUG, "1.0.0", SKILL, "").await;
    let proof = prove(
        &session(w.alice, false),
        Action::AgentPartPublishCommunity,
        w.load(w.alice, SLUG, "1.0.0").await,
    )
    .expect("allowed");
    let v = w
        .market
        .publish_community(&request("req-pub-1"), &proof)
        .await
        .expect("published")
        .version;
    // The racing writer: past the pre-check, straight to the insert.
    let err = forge_db::agent_marketplace::publish_version(
        &w.t.db,
        &system("req-pub-race"),
        &forge_db::agent_marketplace::NewPartVersion {
            slug: v.slug.clone(),
            kind: v.kind.clone(),
            source_project: w.project.project_id,
            version: v.version.clone(),
            source_sha: v.source_sha.clone(),
            tag: v.tag.clone(),
            tag_object: v.source_sha.clone(),
            tag_pusher: Some(w.alice),
            tag_authors: Vec::new(),
            manifest: v.manifest.clone(),
            digest: v.digest.clone(),
            signature: v.signature.clone(),
            key_id: v.key_id.clone(),
            capabilities: Vec::new(),
            published_by: w.alice,
            ci_pipeline_id: None,
            tier: "community",
            owner: Some(w.alice),
            hook_test_pipeline_id: None,
            files: Vec::new(),
        },
    )
    .await
    .expect_err("duplicate");
    assert_reason(&err, ErrorCode::PartVersionExists, "version_exists");
}

/// Review of 82a050e5 (LOW): gstn names the commit it checked; the form
/// sends it back, and a tag moved since then is refused (FG-AGENT-0019
/// `tag_moved`) before anything is published. Only the owner's load reads
/// git, so only the owner learns the tag moved.
#[tokio::test]
async fn a_tag_moved_since_the_check_is_refused() {
    let w = world().await;
    let sha = w.tagged(SLUG, "1.0.0", SKILL, "").await;
    let ok = w
        .market
        .load_for_community_publish(SLUG, PROJECT, "notes/v1.0.0", Some(&sha), Some(w.alice))
        .await
        .expect("load")
        .expect("tag found");
    let proof = prove(
        &session(w.alice, false),
        Action::AgentPartPublishCommunity,
        ok,
    )
    .expect("the commit gstn checked");
    assert_eq!(proof.ctx().target().source_sha, sha);
    let other = "0".repeat(40);
    let err = w
        .market
        .load_for_community_publish(SLUG, PROJECT, "notes/v1.0.0", Some(&other), Some(w.alice))
        .await
        .expect_err("moved");
    assert_reason(&err, ErrorCode::PartTagMoved, "tag_moved");
    // Someone who may not publish learns nothing about the tag.
    let ctx = w
        .market
        .load_for_community_publish(SLUG, PROJECT, "notes/v1.0.0", Some(&other), Some(w.bob))
        .await
        .expect("load")
        .expect("facts");
    prove(
        &session(w.bob, false),
        Action::AgentPartPublishCommunity,
        ctx,
    )
    .expect_err("not bob's namespace");
}
