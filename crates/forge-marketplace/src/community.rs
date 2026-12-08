//! Community parts (plan 16 §10.1, B4; ADR-0032 Amendment 2026-12-04 and
//! B2–B4): a person publishes a part alone, unreviewed, from a project they
//! maintain.
//!
//! - **The slug** is `@<username>/<name>`: the namespace is the person's
//!   username (a username with `.` or `_` has no namespace — the slug rule
//!   refuses it). Another person's namespace is the invisible part's 404.
//! - **The source** (plan 16 §2.1 "made in git, frozen at publication",
//!   kept for this tier): a tag `<name>/v<version>` in a project the owner
//!   maintains, the part in `<name>/` of the tagged tree. No `marketplace`
//!   group, no default-branch check, no pipeline and no hook test: the
//!   tier holds Markdown only (`forge_agent::check_tier` and
//!   `check_tier_content`, `FG-AGENT-0018`), which runs nothing.
//! - **The signature** is the community statement (`sign_part` with
//!   `Tier::Community`); the row's tier and owner never change.
//! - **Revocation** by the owner or an administrator
//!   (`AgentPartRevokeCommunity`).

use forge_agent::{check_tier, check_tier_content, is_namespaced_slug, scan, ScanPolicy, Tier};
use forge_auth::{
    Action, AgentPartTarget, Authorized, CommunityPartCtx, CommunityPartView, ProjectView, Role,
};
use forge_core::{RepositoryState, UserId};
use forge_db::agent_marketplace::{self as db, NewPartFile, NewPartVersion};
use forge_errors::{ErrorCode, ForgeError};

use crate::{
    bounded, caller, change_context, hex, internal, manifest_invalid, manifest_json,
    problems_error, require, tag_ref, version_of_tag, Marketplace, MarketplaceRequest,
    VersionDetail,
};

/// Namespaces no person publishes into, whatever their username (review
/// c9ac0364; the database guard holds the same list).
const RESERVED_NAMESPACES: [&str; 6] = [
    "forge",
    "admin",
    "official",
    "gitstation",
    "system",
    // Plan 16 §11.2 P1: `/api/v1/community-parts/drafts/check` is a route.
    "drafts",
];

/// The community tier's verdict on a parsed part (FG-AGENT-0018): the
/// static scan, `check_tier` and `check_tier_content` (the destructive
/// rules included) — the same functions as the builder and `verify_lock`,
/// and the one verdict publishing and the browser authoring's check share
/// (plan 16 §11.2 P1). A community part names no MCP host: nothing is
/// allowed.
pub(crate) fn community_problems(part: &forge_agent::Part) -> Vec<forge_agent::Problem> {
    let m = &part.manifest;
    let findings = scan(part, &ScanPolicy::default());
    let mut problems = check_tier(m, Tier::Community, &findings);
    let contents: Vec<(&str, &[u8])> = part
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.content.as_slice()))
        .collect();
    problems.append(&mut check_tier_content(m, Tier::Community, &contents));
    problems.append(&mut secret_problems(&contents));
    problems
}

/// The push's secret rules on every file of a community part (re-review
/// of 649dcfd4): a found secret is `secret_detected`; the allow marker
/// that waives a reviewed false positive on a push is **not** available
/// for a part anyone may install (`community_secret_waiver_not_allowed`).
/// Both `FG-GIT-0022`, the subject `<rule> <path>`. The browser check, the
/// browser publication and the tag publication all run it.
pub(crate) fn secret_problems(contents: &[(&str, &[u8])]) -> Vec<forge_agent::Problem> {
    contents
        .iter()
        .filter_map(|(path, bytes)| {
            let (reason, rule) = match forge_git::secret_scan::scan_bytes(bytes) {
                forge_git::secret_scan::SecretScan::Found(rule) => ("secret_detected", rule),
                forge_git::secret_scan::SecretScan::Allowed(rule) => {
                    ("community_secret_waiver_not_allowed", rule)
                }
                forge_git::secret_scan::SecretScan::Clean
                | forge_git::secret_scan::SecretScan::Binary => return None,
            };
            Some(forge_agent::Problem {
                code: ErrorCode::PushSecretDetected,
                reason,
                subject: Some(format!("{rule} {path}")),
            })
        })
        .collect()
}

/// `@<user>/<name>` split, or `FG-AGENT-0001`
/// `community_slug_not_namespaced` / `community_namespace_reserved`.
pub(crate) fn namespace(slug: &str) -> Result<(&str, &str), ForgeError> {
    if !is_namespaced_slug(slug) {
        return Err(manifest_invalid("community_slug_not_namespaced"));
    }
    let (user, name) = slug
        .strip_prefix('@')
        .and_then(|rest| rest.split_once('/'))
        .ok_or_else(|| manifest_invalid("community_slug_not_namespaced"))?;
    if RESERVED_NAMESPACES.contains(&user) {
        return Err(manifest_invalid("community_namespace_reserved"));
    }
    Ok((user, name))
}

impl Marketplace {
    /// The loader of `POST /api/v1/community-parts/@{user}/{name}/versions`:
    /// `None` when the project or the tag is not there (404). Git and the
    /// push audit are read only for a caller `authorize()` could allow (the
    /// namespace's owner with their own Maintainer role on the project — no
    /// administrator bypass, as `authorize()`); anyone else gets the facts
    /// without a pinned commit or a pusher and is refused on them.
    pub async fn load_for_community_publish(
        &self,
        slug: &str,
        project_path: &str,
        tag: &str,
        expected_commit: Option<&str>,
        viewer: Option<UserId>,
    ) -> Result<Option<CommunityPartCtx>, ForgeError> {
        let (user, name) = namespace(slug)?;
        let Some(version) = version_of_tag(name, tag) else {
            return Err(manifest_invalid("tag_invalid"));
        };
        let owner = db::person_named(&self.db, user).await?;
        let Some(project) = db::project_at(&self.db, project_path).await? else {
            return Ok(None);
        };
        let Some(record) = forge_db::resolve::load_project(&self.db, project, viewer).await? else {
            return Ok(None);
        };
        let mut view = CommunityPartView {
            owner,
            tag_pusher: None,
            source: Some(ProjectView {
                visibility: record.access.visibility,
                role: record.access.role,
                pending_deletion: record.access.pending_deletion,
            }),
        };
        let mut target = AgentPartTarget {
            slug: slug.to_owned(),
            version: version.to_owned(),
            source_project: project,
            source_sha: String::new(),
            tag_object: String::new(),
        };
        let may =
            owner.is_some() && owner == viewer && record.access.role >= Some(Role::Maintainer);
        if !may {
            return Ok(Some(CommunityPartCtx::new(target, view)));
        }
        if record.repository.state != RepositoryState::Ready {
            return Err(ForgeError::new(ErrorCode::RepositoryNotReady)
                .with_context("project_id", project.get())
                .with_context("state", record.repository.state.as_str()));
        }
        let name_ref = tag_ref(tag)?;
        let Some(entry) = self
            .browse
            .find_tag(record.repository.id, &name_ref)
            .await?
        else {
            return Ok(None);
        };
        let Some(commit) = entry.commit.clone() else {
            return Ok(None);
        };
        // The commit gstn checked and the form sent back (ADR-0032
        // Amendment 2026-12-07): a tag moved since then is refused.
        if let Some(expected) = expected_commit.filter(|e| *e != commit) {
            return Err(ForgeError::new(ErrorCode::PartTagMoved)
                .with_context("reason", "tag_moved")
                .with_context("tag", tag)
                .with_context("expected", expected)
                .with_context("commit", &commit));
        }
        // Who pushed this tag object (authorize() publishes only the
        // owner's own push; an unknown pusher fails closed).
        let (pusher, _) =
            db::tag_pushers(&self.db, project, name_ref.as_str(), &entry.target).await?;
        view.tag_pusher = pusher;
        target.source_sha = commit;
        target.tag_object = entry.target;
        Ok(Some(CommunityPartCtx::new(target, view)))
    }

    /// Publish the proof's pinned community version (module docs).
    pub async fn publish_community(
        &self,
        request: &MarketplaceRequest,
        proof: &Authorized<CommunityPartCtx>,
    ) -> Result<VersionDetail, ForgeError> {
        require(proof.action(), Action::AgentPartPublishCommunity)?;
        let user = caller(proof.principal(), Action::AgentPartPublishCommunity)?;
        bounded(
            "agent_part_publish_community",
            self.publish_community_inner(request, proof, user, None),
        )
        .await
    }

    /// [`Self::publish_community`] with the browser authoring's per-person
    /// cap counted inside the publication's transaction.
    pub(crate) async fn publish_community_capped(
        &self,
        request: &MarketplaceRequest,
        proof: &Authorized<CommunityPartCtx>,
        limit: u32,
    ) -> Result<VersionDetail, ForgeError> {
        require(proof.action(), Action::AgentPartPublishCommunity)?;
        let user = caller(proof.principal(), Action::AgentPartPublishCommunity)?;
        let cap = db::OwnerCap { owner: user, limit };
        bounded(
            "agent_part_publish_community",
            self.publish_community_inner(request, proof, user, Some(cap)),
        )
        .await
    }

    async fn publish_community_inner(
        &self,
        request: &MarketplaceRequest,
        proof: &Authorized<CommunityPartCtx>,
        user: UserId,
        cap: Option<db::OwnerCap>,
    ) -> Result<VersionDetail, ForgeError> {
        let target = proof.ctx().target();
        if target.source_sha.is_empty() {
            return Err(internal("publish_without_commit"));
        }
        // Plan 16 §11.5 P4: refused before git while the instance forbids
        // community parts (decided again inside the publication's
        // transaction, under the policy's lock).
        self.refuse_while_community_forbidden("publish", &target.slug)
            .await?;
        let (_, name) = namespace(&target.slug)?;
        let record = forge_db::resolve::load_project(&self.db, target.source_project, Some(user))
            .await?
            .ok_or_else(|| internal("source_project_gone"))?;
        let (part, modes) = self
            .read_part(record.repository.id, &target.source_sha, name)
            .await?;
        let part = part.map_err(|p| problems_error(&p))?;
        let m = &part.manifest;
        if m.slug != target.slug || m.version != target.version {
            return Err(manifest_invalid("tag_mismatch")
                .with_context("manifest_slug", m.slug.clone()) // clone: the context owns it
                .with_context("manifest_version", m.version.clone())); // clone: as above
        }
        let problems = community_problems(&part);
        if !problems.is_empty() {
            return Err(problems_error(&problems));
        }
        if db::version(&self.db, &m.slug, &m.version).await?.is_some() {
            return Err(ForgeError::new(ErrorCode::PartVersionExists)
                .with_context("reason", "version_exists"));
        }
        let (pusher, others) = db::tag_pushers(
            &self.db,
            target.source_project,
            tag_ref(&format!("{name}/v{}", m.version))?.as_str(),
            &target.tag_object,
        )
        .await?;
        // authorize() decided on the loaded pusher; the same audit again
        // (defence in depth): only the owner's own push is published.
        if pusher != Some(user) {
            return Err(ForgeError::new(ErrorCode::Forbidden)
                .with_context("reason", "tag_pusher_not_owner"));
        }
        let (kid, signature) = self.sign(&part, Tier::Community).await?;
        let new = NewPartVersion {
            slug: m.slug.clone(), // clone: the row owns it
            kind: m.kind.as_str().to_owned(),
            source_project: target.source_project,
            version: m.version.clone(),            // clone: as slug
            source_sha: target.source_sha.clone(), // clone: as slug
            tag: format!("{name}/v{}", m.version),
            tag_object: target.tag_object.clone(), // clone: as slug
            tag_pusher: pusher,
            tag_authors: others,
            manifest: manifest_json(&part),
            digest: part.digest.to_string(),
            signature,
            key_id: kid,
            capabilities: Vec::new(),
            published_by: user,
            ci_pipeline_id: None,
            tier: Tier::Community.as_str(),
            owner: Some(user),
            hook_test_pipeline_id: None,
            files: part
                .files
                .iter()
                .map(|f| NewPartFile {
                    path: f.path.clone(), // clone: the row owns it
                    mode: modes
                        .iter()
                        .find(|(p, _)| *p == f.path)
                        .map_or("100644", |(_, m)| *m),
                    sha256: hex(&f.sha256),
                    content: f.content.clone(), // clone: as path
                })
                .collect(),
        };
        let ctx = change_context(request, proof.principal(), user);
        db::publish_version_capped(&self.db, &ctx, &new, cap).await?;
        tracing::info!(
            target: "forge_marketplace",
            event = "forge.agent.part_published",
            request_id = %request.request_id,
            slug = %new.slug,
            version = %new.version,
            kind = %new.kind,
            tier = "community",
            source_project_id = new.source_project.get(),
            source_sha = %new.source_sha,
            digest = %new.digest,
            key_id = %new.key_id,
            files = new.files.len(),
            published_by = user.get(),
            "community agent part version published"
        );
        self.version(&new.slug, &new.version)
            .await?
            .ok_or_else(|| internal("published_version_missing"))
    }

    /// The loader of the community revoke route: the stored community
    /// version and its owner (`None`: no such community version).
    pub async fn load_community_version(
        &self,
        slug: &str,
        version: &str,
    ) -> Result<Option<CommunityPartCtx>, ForgeError> {
        let Some(stored) = db::version(&self.db, slug, version).await? else {
            return Ok(None);
        };
        if stored.tier != Tier::Community.as_str() {
            return Ok(None);
        }
        Ok(Some(CommunityPartCtx::new(
            AgentPartTarget {
                slug: stored.slug,
                version: stored.version,
                source_project: forge_core::ProjectId::new(stored.source_project_id),
                source_sha: stored.source_sha,
                tag_object: String::new(),
            },
            CommunityPartView {
                owner: stored.owner_user_id.map(UserId::new),
                tag_pusher: None,
                source: None,
            },
        )))
    }

    /// Revoke the proof's community version for `reason` (as [`Self::revoke`]).
    pub async fn revoke_community(
        &self,
        request: &MarketplaceRequest,
        proof: &Authorized<CommunityPartCtx>,
        reason: &str,
    ) -> Result<VersionDetail, ForgeError> {
        require(proof.action(), Action::AgentPartRevokeCommunity)?;
        let user = caller(proof.principal(), Action::AgentPartRevokeCommunity)?;
        let ctx = change_context(request, proof.principal(), user);
        self.revoke_target(request, &ctx, proof.ctx().target(), user, reason)
            .await
    }
}
