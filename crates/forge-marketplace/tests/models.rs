#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)] // tests may fail loudly
// Tests sign with a synthetic seed (clippy.toml).
#![allow(clippy::disallowed_methods)]
//! Plan 16 §11.3 P2 against a migrated database: the builder without a
//! project resolves a signed base and the person's slot choices to pinned
//! published versions and builds them for no project; the ZIP is the same
//! bytes every time; a person's models are saved, versioned
//! (compare-and-swap) and archived only through a proof of their own.
//! Synthetic users, keys and parts only.

use forge_auth::{prove, AccountKind, Action, AgentModelCtx, Credential, InstanceCtx, Principal};
use forge_core::config::AgentConfig;
use forge_core::{ProjectId, RequestId, UserId, Visibility};
use forge_db::change::{Actor, ChangeContext};
use forge_db::projects::{self, NewProject};
use forge_db::test_support::FreshDb;
use forge_db::users::{self, NewUser};
use forge_errors::ErrorCode;
use forge_git::browse::{BrowseLimits, Browser};
use forge_git::{Git, GitConfig, StorageRoot};
use forge_marketplace::{Marketplace, MarketplaceRequest, ModelSource};
use serde_json::json;

const SEED: [u8; 32] = [7u8; 32];

fn ctx(user: Option<UserId>, s: &str) -> ChangeContext {
    let actor = user.map_or(Actor::System, Actor::User);
    ChangeContext::new(actor, RequestId::parse(s).expect("request id"))
}

fn session(user: UserId) -> Principal {
    Principal::authenticated(user, false, true, Credential::Session, AccountKind::Human)
}

fn request(s: &str) -> MarketplaceRequest {
    MarketplaceRequest {
        request_id: RequestId::parse(s).expect("id"),
        credential_id: None,
    }
}

struct World {
    t: FreshDb,
    _home: tempfile::TempDir,
    _root: tempfile::TempDir,
    market: Marketplace,
    olga: UserId,
    dave: UserId,
    project: ProjectId,
}

async fn world() -> World {
    let t = FreshDb::migrated().await;
    let mut ids = Vec::new();
    for name in ["olga", "dave"] {
        let u = users::create(
            &t.db,
            &ctx(None, &format!("req-{name}")),
            &NewUser::human(name, name, &format!("{name}@example.test")),
        )
        .await
        .expect("user");
        ids.push(u);
    }
    let mut new = NewProject::new("parts", ids[0].namespace_id, "parts", ids[0].user_id);
    new.visibility = Visibility::Private;
    let parts = projects::create(&t.db, &ctx(None, "req-parts"), &new)
        .await
        .expect("project");
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let git = Git::new(GitConfig::new("git", home.path()));
    let storage = StorageRoot::open(root.path()).expect("root");
    let browser = Browser::new(git, storage, BrowseLimits::default());
    let public = forge_agent::public_key_from_seed(&SEED).expect("public key");
    t.exec_superuser(&format!(
        "SELECT forge.agent_signing_key_manage('register', '1', '{public}', NULL, 'req-key')"
    ))
    .await;
    let market = Marketplace::new(
        t.db.clone(),
        browser,
        AgentConfig {
            signing_keys_file: None,
            parts_repository: "agents/parts".to_owned(),
            mcp_allowed_hosts: Vec::new(),
            hook_test_image: None,
        },
    );
    World {
        t,
        _home: home,
        _root: root,
        market,
        olga: ids[0].user_id,
        dave: ids[1].user_id,
        project: parts.project_id,
    }
}

impl World {
    /// Publish (stable) the part of `toml` and `files`, with `extra` in the
    /// stored manifest (a base's own fields, as `manifest_json` stores them).
    async fn publish(&self, toml: &str, files: &[(&str, &str)], extra: serde_json::Value) {
        self.publish_as(toml, files, extra, forge_agent::Tier::Official)
            .await;
    }

    /// [`Self::publish`] at `tier` (a community version is olga's, signed
    /// with the community statement, without a pipeline).
    async fn publish_as(
        &self,
        toml: &str,
        files: &[(&str, &str)],
        extra: serde_json::Value,
        tier: forge_agent::Tier,
    ) {
        let community = tier == forge_agent::Tier::Community;
        let mut entries = vec![forge_agent::TreeEntry::file(forge_agent::MANIFEST, toml)];
        for (p, c) in files {
            entries.push(forge_agent::TreeEntry::file(p, *c));
        }
        let part = forge_agent::parse_part(&entries).expect("part");
        let m = &part.manifest;
        let (slug, kind, version) = (m.slug.clone(), m.kind.as_str(), m.version.clone());
        let mut manifest = json!({
            "slug": slug, "kind": kind, "version": version, "requires": m.requires,
        });
        if let (Some(o), Some(e)) = (manifest.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        let signature = if community {
            forge_agent::sign_part(&SEED, &part.digest, tier).expect("sign")
        } else {
            forge_agent::sign_digest(&SEED, &part.digest).expect("sign")
        };
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let tag = version.replace('.', "-");
        forge_db::agent_marketplace::publish_version(
            &self.t.db,
            &ctx(
                Some(self.olga),
                &format!("req-pub-{}-{tag}", slug.replace(['@', '/'], "")),
            ),
            &forge_db::agent_marketplace::NewPartVersion {
                slug: slug.clone(),
                kind: kind.to_owned(),
                source_project: self.project,
                version: version.clone(),
                source_sha: "a".repeat(40),
                tag: format!("{}/v{version}", slug.rsplit('/').next().unwrap_or(&slug)),
                tag_object: "a".repeat(40),
                tag_pusher: Some(self.olga),
                tag_authors: Vec::new(),
                manifest,
                digest: part.digest.to_string(),
                signature,
                key_id: "1".to_owned(),
                capabilities: Vec::new(),
                published_by: self.olga,
                ci_pipeline_id: (!community).then_some(1),
                tier: tier.as_str(),
                owner: community.then_some(self.olga),
                hook_test_pipeline_id: None,
                files: part
                    .files
                    .iter()
                    .map(|f| forge_db::agent_marketplace::NewPartFile {
                        path: f.path.clone(),
                        mode: "100644",
                        sha256: hex(&f.sha256),
                        content: f.content.clone(),
                    })
                    .collect(),
            },
        )
        .await
        .expect("publish");
        forge_db::agent_marketplace::set_channel_stable(
            &self.t.db,
            &ctx(
                Some(self.olga),
                &format!("req-stable-{}-{tag}", slug.replace(['@', '/'], "")),
            ),
            &slug,
            &version,
        )
        .await
        .expect("stable");
    }

    async fn catalog(&self) {
        self.publish(
            "slug = \"claude-code-v2\"\nkind = \"adapter\"\nversion = \"1.0.0\"\nfiles = [\"CLAUDE.md\"]\n",
            &[("CLAUDE.md", "# Synthetic\n")],
            json!({}),
        )
        .await;
        for (name, version) in [
            ("rust-reviewer", "1.0.0"),
            ("rust-reviewer", "1.2.0"),
            ("go-reviewer", "1.0.0"),
        ] {
            let path = format!(".claude/agents/{name}.md");
            self.publish(
                &format!(
                    "slug = \"{name}\"\nkind = \"agent\"\nversion = \"{version}\"\nfiles = [\"{path}\"]\n"
                ),
                &[(&path, &format!("# {name} {version}\n"))],
                json!({}),
            )
            .await;
        }
        self.publish(
            "slug = \"standard\"\nkind = \"base\"\nversion = \"1.0.0\"\n\
             adapter = \"claude-code-v2@^1\"\nparts = [\"rust-reviewer@^1\"]\n\n\
             [[slots]]\nname = \"reviewer\"\nkind = \"agent\"\ndefault = \"rust-reviewer\"\n",
            &[],
            json!({
                "adapter": "claude-code-v2@^1", "parts": ["rust-reviewer@^1"],
                "slots": [{"name": "reviewer", "kind": "agent", "default": "rust-reviewer",
                           "optional": false}],
            }),
        )
        .await;
    }
}

fn base_source(reviewer: Option<&str>) -> serde_json::Value {
    match reviewer {
        Some(r) => json!({"base": "standard@1.0.0", "overrides": {"reviewer": r}}),
        None => json!({"base": "standard@1.0.0"}),
    }
}

#[tokio::test]
async fn a_base_resolves_to_pinned_versions_and_the_zip_is_the_same_bytes() {
    let w = world().await;
    w.catalog().await;
    let source = ModelSource::parse(&base_source(None)).expect("source");
    let built = w.market.preview_model(&source).await.expect("build");
    let pinned: Vec<(&str, &str, &str)> = built
        .selection
        .iter()
        .map(|s| (s.slug.as_str(), s.version.as_str(), s.selected_by.as_str()))
        .collect();
    assert_eq!(
        pinned,
        [
            ("claude-code-v2", "1.0.0", "base"),
            ("rust-reviewer", "1.2.0", "base")
        ]
    );
    let lock = String::from_utf8(built.compiled.lock.clone()).expect("utf-8");
    assert!(!lock.contains("project_id"), "{lock}");
    // The slot replaced by the person's choice.
    let other = w
        .market
        .preview_model(&ModelSource::parse(&base_source(Some("go-reviewer@^1"))).expect("src"))
        .await
        .expect("build");
    assert!(other
        .selection
        .iter()
        .any(|s| s.slug == "go-reviewer" && s.selected_by == "user"));
    assert!(!other.selection.iter().any(|s| s.slug == "rust-reviewer"));
    // The same build, the same ZIP; the ZIP reads back to the build.
    let again = w.market.build_model(&built.selection).await.expect("again");
    let zip = built.zip().expect("zip");
    assert_eq!(zip, again.zip().expect("zip"));
    let read = forge_agent::read_export_zip(&zip).expect("read");
    assert_eq!(read.len(), built.compiled.written().len());
    // A base that does not exist, a slot it does not have.
    for (bad, reason) in [
        (json!({"base": "missing@1.0.0"}), "base_not_found"),
        (json!({"base": "rust-reviewer@1.0.0"}), "not_a_base"),
        (
            json!({"base": "standard@1.0.0", "overrides": {"nope": "go-reviewer"}}),
            "slot_unknown",
        ),
    ] {
        let err = w
            .market
            .preview_model(&ModelSource::parse(&bad).expect("shape"))
            .await
            .expect_err(reason);
        assert_eq!(err.code(), ErrorCode::SelectionUnresolved, "{bad}");
        assert!(err.to_string().contains(reason), "{err}");
    }
    w.t.drop_now().await;
}

#[tokio::test]
async fn a_model_is_saved_versioned_and_archived_by_its_owner_only() {
    let w = world().await;
    w.catalog().await;
    let create = prove(&session(w.olga), Action::AgentModelSave, InstanceCtx).expect("proof");
    let saved = w
        .market
        .create_model(
            &request("req-create"),
            &create,
            "Rust backend",
            &base_source(None),
        )
        .await
        .expect("create");
    assert_eq!(saved.version, 1);
    let model_ctx = w
        .market
        .load_model(saved.model_id)
        .await
        .expect("load")
        .expect("there");
    let read = prove(&session(w.olga), Action::AgentModelRead, model_ctx.clone()).expect("read");
    let stored = w.market.model(&read).await.expect("model").expect("there");
    assert_eq!(
        stored.latest_lock_digest.as_deref(),
        Some(saved.lock_digest.as_str())
    );
    // Another person cannot even prove a read of it.
    let err =
        prove(&session(w.dave), Action::AgentModelRead, model_ctx.clone()).expect_err("foreign");
    assert_eq!(err.code(), ErrorCode::NotFound);
    let save = prove(&session(w.olga), Action::AgentModelSave, model_ctx.clone()).expect("proof");
    let v2 = w
        .market
        .save_model_version(
            &request("req-v2"),
            &save,
            1,
            &base_source(Some("go-reviewer")),
        )
        .await
        .expect("v2");
    assert_eq!(v2.version, 2);
    assert_ne!(v2.lock_digest, saved.lock_digest);
    // A save from the older view is the compare-and-swap's conflict.
    let err = w
        .market
        .save_model_version(&request("req-v2b"), &save, 1, &base_source(None))
        .await
        .expect_err("stale");
    assert_eq!(err.code(), ErrorCode::AgentModelVersionConflict);
    // A proof of another action is refused before anything is written.
    let read = prove(&session(w.olga), Action::AgentModelRead, model_ctx.clone()).expect("read");
    let err = w
        .market
        .archive_model(&request("req-archive-wrong"), &read)
        .await
        .expect_err("wrong proof");
    assert_eq!(err.code(), ErrorCode::Internal);
    let archive = prove(
        &session(w.olga),
        Action::AgentModelArchive,
        AgentModelCtx::new(saved.model_id, w.olga),
    )
    .expect("proof");
    assert!(w
        .market
        .archive_model(&request("req-archive"), &archive)
        .await
        .expect("archive"));
    let err = w
        .market
        .save_model_version(&request("req-v3"), &save, 2, &base_source(None))
        .await
        .expect_err("archived");
    assert_eq!(err.code(), ErrorCode::AgentModelVersionConflict);
    // The saved version rebuilds to the lock it saved.
    let v1 = w
        .market
        .model_version(&read, 1)
        .await
        .expect("read")
        .expect("v1");
    let rebuilt = w
        .market
        .build_model(&forge_marketplace::models::stored_selection(&v1.selection).expect("sel"))
        .await
        .expect("rebuild");
    assert_eq!(rebuilt.compiled.lock_digest, v1.lock_digest);
    assert_eq!(w.market.models(w.dave, true).await.expect("list").len(), 0);
    w.t.drop_now().await;
}

/// Plan 16 §11.5 P4: while an administrator forbids community parts, a
/// preview, a ZIP and a saved model that hold one are FG-AGENT-0026 (and
/// so is a community base); allowed again, the same selection builds.
#[tokio::test]
async fn community_parts_are_refused_while_forbidden() {
    let w = world().await;
    w.catalog().await;
    w.publish_as(
        "slug = \"@olga/notes\"
kind = \"skill\"
version = \"1.0.0\"
         files = [\".claude/skills/notes/SKILL.md\"]
",
        &[(
            ".claude/skills/notes/SKILL.md",
            "---
name: notes
description: Summarise a diff.
---
# Notes
",
        )],
        json!({}),
        forge_agent::Tier::Community,
    )
    .await;
    w.publish_as(
        "slug = \"@olga/std\"
kind = \"base\"
version = \"1.0.0\"
         adapter = \"claude-code-v2@^1\"
parts = [\"rust-reviewer@^1\"]
",
        &[],
        json!({"adapter": "claude-code-v2@^1", "parts": ["rust-reviewer@^1"], "slots": []}),
        forge_agent::Tier::Community,
    )
    .await;
    let pinned = json!({"selection": [
        {"slug": "claude-code-v2", "version": "1.0.0"},
        {"slug": "@olga/notes", "version": "1.0.0"},
    ]});
    let source = ModelSource::parse(&pinned).expect("source");
    let community_base = ModelSource::parse(&json!({"base": "@olga/std@1.0.0"})).expect("base");
    w.market.preview_model(&source).await.expect("allowed");
    w.market
        .preview_model(&community_base)
        .await
        .expect("allowed base");

    forge_db::agent_policy::set_community_policy(
        &w.t.db,
        &ctx(Some(w.dave), "req-forbid"),
        w.dave,
        true,
    )
    .await
    .expect("forbid");
    let err = w
        .market
        .preview_model(&source)
        .await
        .expect_err("forbidden");
    assert_eq!(err.code(), ErrorCode::CommunityPartsDisabled);
    let text = format!("{err:?}");
    assert!(
        text.contains("build") && text.contains("@olga/notes@1.0.0"),
        "{text}"
    );
    let err = w
        .market
        .preview_model(&community_base)
        .await
        .expect_err("forbidden base");
    assert_eq!(err.code(), ErrorCode::CommunityPartsDisabled);
    assert!(format!("{err:?}").contains("base"), "{err:?}");
    let create = prove(&session(w.olga), Action::AgentModelSave, InstanceCtx).expect("proof");
    let err = w
        .market
        .create_model(&request("req-create-forbidden"), &create, "Notes", &pinned)
        .await
        .expect_err("not saved");
    assert_eq!(err.code(), ErrorCode::CommunityPartsDisabled);
    assert!(w
        .market
        .models(w.olga, true)
        .await
        .expect("list")
        .is_empty());
    // An official-only selection still builds.
    w.market
        .preview_model(&ModelSource::parse(&base_source(None)).expect("src"))
        .await
        .expect("official only");

    forge_db::agent_policy::set_community_policy(
        &w.t.db,
        &ctx(Some(w.dave), "req-allow"),
        w.dave,
        false,
    )
    .await
    .expect("allow");
    w.market
        .preview_model(&source)
        .await
        .expect("allowed again");
    w.t.drop_now().await;
}
