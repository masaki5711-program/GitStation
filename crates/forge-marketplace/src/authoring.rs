//! Browser part authoring (plan 16 §11.2 P1, ADR-0032 Amendment 2026-12-07
//! P1): a person who uses neither Claude nor git writes a community part
//! in the browser — kind (skill / command / agent / rule), name,
//! description, Markdown body, version — and publishes it.
//!
//! - **The files are the server's**: [`render`] writes `part.toml` and the
//!   one Markdown file at the kind's path with the narrow front matter the
//!   community tier allows (`name` / `description`; `description` only for
//!   command and rule). The person writes only the body.
//! - **The check** ([`check_draft`], `POST
//!   /api/v1/community-parts/drafts/check`) writes nothing and answers the
//!   publish verdict: `parse_part`, then the community verdict
//!   (`community::community_problems`: the static scan, `check_tier`,
//!   `check_tier_content` and its destructive rules) — the one function
//!   publishing runs.
//! - **Publishing** ([`PartAuthor::author`], `POST
//!   /api/v1/community-parts/{user}/{name}/author`), in this order; every
//!   check runs before git writes anything:
//!   1. the draft rendered and judged as above (`FG-AGENT-0018`,
//!      `FG-AGENT-0001`), the signing key configured, the version not
//!      published (`FG-AGENT-0012`);
//!   2. the caller's private project `<login>/agent-parts`: created on the
//!      first use (`ProjectCreate` on their namespace, decided again inside
//!      the create transaction) and its repository provisioned now
//!      (`FG-AGENT-0020` when it cannot be);
//!   3. the ref updates decided like a push (`authorize_ref_updates`: the
//!      `main` fast-forward or create and the tag create, the protection
//!      rules);
//!   4. the objects (a temporary index: `<name>/part.toml`, the Markdown
//!      file, older files of `<name>/` removed), the annotated tag (`git
//!      mktag`, the tagger the caller) and ONE `update-ref` transaction:
//!      `main` compare-and-swap and the tag create. A lost swap is built
//!      again on the new head (3 attempts); a tag that exists is
//!      `FG-AGENT-0012 tag_exists`;
//!   5. the push recorded (`repository.pushed`, the pusher the caller —
//!      the same recorder as a push, so community publishing's
//!      `tag_pusher` check passes);
//!   6. the existing community publication of the tag's commit
//!      (`load_for_community_publish` with the expected commit, `prove`,
//!      `publish_community`).
//!
//!   A failure in 5 or 6 is `FG-AGENT-0021` (the tag is kept). The same
//!   request again finds the tag: when it names the same part digest, was
//!   tagged by the caller and nobody else pushed it, only the record (when
//!   missing) and the publication run.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use forge_agent::{parse_part, Part, Problem, TreeEntry};
use forge_auth::{
    authorize_ref_updates, prove, AccountFacts, Action, Authorized, LoadedParent, LoadedProject,
    LoadedUserNamespace, ParentCtx, Principal, ProjectCtx, RefUpdate, RefUpdateCtx, Role,
};
use forge_core::{
    ObjectId, ProjectId, PushRecord, PushRecorder, PushUpdateKind, PushedCommits, PushedRef,
    Pusher, RefName, RepoId, RepositoryState, UserId, Visibility,
};
use forge_db::agent_marketplace as db;
use forge_db::change::{Actor, ChangeContext};
use forge_db::projects::{self, NewProject, ParentAccess};
use forge_db::repositories::{self, MarkReady};
use forge_errors::{ErrorCode, ForgeError};
use forge_git::browse::RepoPath;
use forge_git::commit::CommitIdentity;
use forge_git::file_commit::{FilePath, ObjectsChange};
use forge_git::tag::NewTag;
use forge_git::{Git, RefChange, StorageRoot};

use crate::community::{community_problems, namespace};
use crate::{
    caller, internal, key_file, problems_error, require, tag_ref, Marketplace, MarketplaceRequest,
    VersionDetail, MAX_ENTRIES,
};

/// The project segment of a person's parts repository.
pub const AGENT_PARTS_SEGMENT: &str = "agent-parts";
/// The branch the parts are committed on.
pub const AGENT_PARTS_BRANCH: &str = "refs/heads/main";
/// The longest body (bytes).
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// The longest description (characters).
pub const MAX_DESCRIPTION_CHARS: usize = 300;
/// Each git step.
const GIT_TIMEOUT: Duration = Duration::from_secs(20);
/// The repository's creation (git init, configuration).
const PROVISION_TIMEOUT: Duration = Duration::from_secs(30);
/// Marking the repository ready.
const MARK_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// Builds of the commit when `main` moved meanwhile.
const ATTEMPTS: u32 = 3;
/// Attempts to record the push.
const RECORD_ATTEMPTS: u32 = 2;

/// The kinds a person writes in the browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorKind {
    Skill,
    Command,
    Agent,
    Rule,
}

impl AuthorKind {
    pub const ALL: [AuthorKind; 4] = [Self::Skill, Self::Command, Self::Agent, Self::Rule];

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Command => "command",
            Self::Agent => "agent",
            Self::Rule => "rule",
        }
    }

    /// The one Markdown file's path inside the part (the community tier's
    /// allow-list, ADR-0032 Amendment 2026-12-04 §4).
    pub fn file_path(self, name: &str) -> String {
        match self {
            Self::Skill => format!(".claude/skills/{name}/SKILL.md"),
            Self::Command => format!(".claude/commands/{name}.md"),
            Self::Agent => format!(".claude/agents/{name}.md"),
            Self::Rule => format!(".claude/rules/{name}.md"),
        }
    }

    /// The narrow front matter (the keys the tier allows for the kind).
    fn front_matter(self, name: &str, description: &str) -> String {
        match self {
            Self::Skill | Self::Agent => {
                format!("---\nname: {name}\ndescription: {description}\n---\n")
            }
            Self::Command | Self::Rule => format!("---\ndescription: {description}\n---\n"),
        }
    }
}

/// What the person wrote (the name is the route's `{name}`).
#[derive(Debug, Clone, Copy)]
pub struct Draft<'a> {
    pub kind: &'a str,
    pub description: &'a str,
    pub body: &'a str,
    pub version: &'a str,
}

/// The part the server writes for a draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    /// `@<login>/<name>`.
    pub slug: String,
    pub name: String,
    pub kind: AuthorKind,
    pub version: String,
    /// `(path inside the part, content)`: `part.toml` first.
    pub files: Vec<(String, String)>,
}

/// The check's answer: the files and every problem the publication would
/// refuse (empty: it would publish).
#[derive(Debug, Clone)]
pub struct Verdict {
    pub rendered: Rendered,
    pub problems: Vec<Problem>,
    /// `sha256:<hex>` when the part parsed.
    pub digest: Option<String>,
}

fn invalid(param: &'static str, reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::RequestInvalid)
        .with_context("param", param)
        .with_context("reason", reason)
}

fn plain_slug(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

/// `x.y.z` (each 1..=9 digits, no leading zero but `0`).
fn plain_version(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| {
            (1..=9).contains(&p.len())
                && p.bytes().all(|b| b.is_ascii_digit())
                && (p.len() == 1 || !p.starts_with('0'))
        })
}

/// The files of `draft` under `@<login>/<name>` (module docs).
/// `FG-WEB-0006` for a field outside its shape (`param`, `reason`),
/// `FG-AGENT-0001` for a login or name that has no community namespace.
pub fn render(login: &str, name: &str, draft: &Draft<'_>) -> Result<Rendered, ForgeError> {
    let kind = AuthorKind::parse(draft.kind).ok_or_else(|| invalid("kind", "not_authorable"))?;
    if !plain_slug(name) {
        return Err(invalid("name", "invalid"));
    }
    let description = draft.description.trim();
    if description.is_empty() {
        return Err(invalid("description", "blank"));
    }
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(invalid("description", "too_long"));
    }
    if description.chars().any(char::is_control) {
        return Err(invalid("description", "control"));
    }
    let body = draft.body.replace("\r\n", "\n");
    if body.trim().is_empty() {
        return Err(invalid("body", "blank"));
    }
    if body.len() > MAX_BODY_BYTES {
        return Err(invalid("body", "too_long"));
    }
    if body.contains('\0') {
        return Err(invalid("body", "control"));
    }
    if !plain_version(draft.version) {
        return Err(invalid("version", "not_x_y_z"));
    }
    let slug = format!("@{login}/{name}");
    namespace(&slug)?;
    let path = kind.file_path(name);
    let mut markdown = kind.front_matter(name, description);
    markdown.push_str(&body);
    if !markdown.ends_with('\n') {
        markdown.push('\n');
    }
    let manifest = format!(
        "slug = \"{slug}\"\nkind = \"{}\"\nversion = \"{}\"\ncapabilities = []\nfiles = [\"{path}\"]\n",
        kind.as_str(),
        draft.version
    );
    Ok(Rendered {
        slug,
        name: name.to_owned(),
        kind,
        version: draft.version.to_owned(),
        files: vec![("part.toml".to_owned(), manifest), (path, markdown)],
    })
}

fn entries(rendered: &Rendered) -> Vec<TreeEntry> {
    rendered
        .files
        .iter()
        .map(|(p, c)| TreeEntry::file(p, c.as_bytes()))
        .collect()
}

/// The publication's verdict on `draft` (module docs): writes nothing.
pub fn check_draft(login: &str, name: &str, draft: &Draft<'_>) -> Result<Verdict, ForgeError> {
    let rendered = render(login, name, draft)?;
    let (problems, digest) = match parse_part(&entries(&rendered)) {
        Err(problems) => (problems, None),
        Ok(part) => (community_problems(&part), Some(part.digest.to_string())),
    };
    Ok(Verdict {
        rendered,
        problems,
        digest,
    })
}

/// The part of `rendered` when the publication would take it; the most
/// serious problem as the error otherwise.
fn judged(rendered: &Rendered) -> Result<Part, ForgeError> {
    let part = parse_part(&entries(rendered)).map_err(|p| problems_error(&p))?;
    let problems = community_problems(&part);
    if !problems.is_empty() {
        return Err(problems_error(&problems));
    }
    Ok(part)
}

fn repo_unavailable(reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::PartAuthoringRepoUnavailable).with_context("reason", reason)
}

fn version_exists(reason: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::PartVersionExists).with_context("reason", reason)
}

/// `FG-AGENT-0021` with the step, the cause's code and the cause chained.
fn incomplete(reason: &'static str, cause: ForgeError) -> ForgeError {
    ForgeError::new(ErrorCode::PartAuthoringPublishIncomplete)
        .with_context("reason", reason)
        .with_context("cause_code", cause.code().id())
        .with_source(cause)
}

fn zero_like(id: &ObjectId) -> Result<ObjectId, ForgeError> {
    ObjectId::parse(&"0".repeat(id.as_str().len()))
}

impl Marketplace {
    /// The login (personal namespace segment) of `user`, `None` without
    /// one.
    pub async fn login_of(&self, user: UserId) -> Result<Option<String>, ForgeError> {
        Ok(forge_db::notes::own_namespace(&self.db, user)
            .await?
            .map(|(_, segment)| segment))
    }

    /// The check route's body (module docs): the caller's own namespace.
    pub async fn check_draft(
        &self,
        user: UserId,
        name: &str,
        draft: &Draft<'_>,
    ) -> Result<Verdict, ForgeError> {
        let Some(login) = self.login_of(user).await? else {
            return Err(ForgeError::new(ErrorCode::PartManifestInvalid)
                .with_context("reason", "community_slug_not_namespaced"));
        };
        check_draft(&login, name, draft)
    }

    /// The loader of the author route: the personal namespace of the
    /// person whose login is `user` (`None`: no such person — the 404).
    pub async fn load_author_namespace(&self, user: &str) -> Result<Option<ParentCtx>, ForgeError> {
        let Some(owner) = db::person_named(&self.db, user).await? else {
            return Ok(None);
        };
        let Some((namespace, _)) = forge_db::notes::own_namespace(&self.db, owner).await? else {
            return Ok(None);
        };
        Ok(Some(ParentCtx::new(LoadedParent::User(
            LoadedUserNamespace {
                namespace,
                owner,
                // `person_named` reads humans only.
                owner_kind: forge_auth::AccountKind::Human,
            },
        ))))
    }
}

/// The person's parts repository, ready.
#[derive(Debug, Clone, Copy)]
struct PartsRepo {
    project: ProjectId,
    repo: RepoId,
    loaded: LoadedProject,
    created: bool,
}

/// What git holds after step 4 (or found by a retry).
#[derive(Debug, Clone)]
struct Written {
    commit: ObjectId,
    tag_object: ObjectId,
    /// `main` before and after, when this request moved it.
    main: Option<(Option<ObjectId>, ObjectId)>,
    /// The caller's push of the tag is recorded already (a retry).
    recorded: bool,
}

/// A published browser-authored version.
#[derive(Debug, Clone)]
pub struct Authored {
    pub detail: VersionDetail,
    pub project: ProjectId,
    /// `<login>/agent-parts`.
    pub project_path: String,
    pub commit: String,
    /// `<name>/v<version>`.
    pub tag: String,
    /// The parts repository was created by this request.
    pub repository_created: bool,
    /// A retry: git was written by an earlier request.
    pub resumed: bool,
}

/// Writes and publishes browser-authored parts (module docs).
#[derive(Clone)]
pub struct PartAuthor {
    market: Marketplace,
    git: Git,
    storage: StorageRoot,
    recorder: Arc<dyn PushRecorder>,
}

impl std::fmt::Debug for PartAuthor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartAuthor").finish_non_exhaustive()
    }
}

impl PartAuthor {
    /// `recorder` is the push path's (`forge serve`: the database).
    pub fn new(
        market: Marketplace,
        git: Git,
        storage: StorageRoot,
        recorder: Arc<dyn PushRecorder>,
    ) -> Self {
        Self {
            market,
            git,
            storage,
            recorder,
        }
    }

    /// Write `draft` as `@<owner>/<name>` and publish it (module docs).
    pub async fn author(
        &self,
        request: &MarketplaceRequest,
        proof: &Authorized<ParentCtx>,
        name: &str,
        draft: &Draft<'_>,
    ) -> Result<Authored, ForgeError> {
        require(proof.action(), Action::AgentPartAuthorPublish)?;
        let user = caller(proof.principal(), Action::AgentPartAuthorPublish)?;
        let db = &self.market.db;
        let login = match forge_db::notes::own_namespace(db, user).await? {
            Some((namespace, segment)) if namespace == *proof.id() => segment,
            _ => {
                return Err(
                    repo_unavailable("own_namespace_missing").with_context("user_id", user.get())
                )
            }
        };
        // Step 1: everything the publication would refuse, before git.
        let rendered = render(&login, name, draft)?;
        let part = judged(&rendered)?;
        if self.market.config.signing_keys_file.is_none() {
            return Err(key_file("not_configured"));
        }
        if db::version(db, &rendered.slug, &rendered.version)
            .await?
            .is_some()
        {
            return Err(version_exists("version_exists"));
        }
        // A part keeps its kind (the publication refuses another one).
        if let Some(published) = db::part(db, &rendered.slug)
            .await?
            .and_then(|versions| versions.into_iter().next())
        {
            if published.kind != rendered.kind.as_str() {
                return Err(
                    version_exists("kind_changed").with_context("published_kind", published.kind)
                );
            }
        }
        let identity = identity(db, user).await?;
        // Step 2.
        let repo = self.ensure_repo(request, proof, user, &login).await?;
        let project_path = format!("{login}/{AGENT_PARTS_SEGMENT}");
        let tag = format!("{name}/v{}", rendered.version);
        let tag_name = tag_ref(&tag)?;
        // Steps 3 and 4, or what an earlier request wrote.
        let existing = self
            .git
            .read_ref(&self.storage, repo.repo, &tag_name, GIT_TIMEOUT)
            .await?;
        let resumed = existing.is_some();
        let written = match existing {
            Some(tag_object) => {
                self.resume(&repo, &tag_name, tag_object, &part, user, &identity)
                    .await?
            }
            None => {
                self.write(proof.principal(), &repo, &rendered, &tag_name, &identity)
                    .await?
            }
        };
        let fail = |e: ForgeError| {
            e.with_context("slug", rendered.slug.clone()) // clone: each error owns its context
                .with_context("tag", tag.clone()) // clone: as above
                .with_context("project_id", repo.project.get())
                .with_context("commit", written.commit.as_str().to_owned())
                .with_context("tag_object", written.tag_object.as_str().to_owned())
        };
        // Step 5.
        if !written.recorded {
            self.record(request, proof.principal(), user, &repo, &tag_name, &written)
                .await
                .map_err(|e| fail(incomplete("record_failed", e)))?;
        }
        // Step 6.
        let detail = self
            .publish(
                request,
                proof.principal(),
                user,
                (&rendered.slug, &project_path, &tag),
                &written.commit,
            )
            .await
            .map_err(fail)?;
        tracing::info!(
            target: "forge_marketplace",
            event = "forge.agent.part_authored",
            request_id = %request.request_id,
            slug = %rendered.slug,
            version = %rendered.version,
            kind = rendered.kind.as_str(),
            project_id = repo.project.get(),
            commit = %written.commit.as_str(),
            repository_created = repo.created,
            resumed,
            user_id = user.get(),
            "community agent part written in the browser and published"
        );
        Ok(Authored {
            detail,
            project: repo.project,
            project_path,
            commit: written.commit.as_str().to_owned(),
            tag,
            repository_created: repo.created,
            resumed,
        })
    }

    /// Step 2: `<login>/agent-parts`, created and provisioned when needed.
    async fn ensure_repo(
        &self,
        request: &MarketplaceRequest,
        proof: &Authorized<ParentCtx>,
        user: UserId,
        login: &str,
    ) -> Result<PartsRepo, ForgeError> {
        let db = &self.market.db;
        let found = projects_in(db, login).await?;
        let (project, created) = match found {
            Some(project) => (project, false),
            None => match self.create(request, proof, user).await {
                Ok(project) => (project, true),
                // A concurrent request created it first: use that one.
                Err(e) if e.code() == ErrorCode::NamespacePathTaken => {
                    match projects_in(db, login).await? {
                        Some(project) => (project, false),
                        None => return Err(repo_unavailable("name_taken").with_source(e)),
                    }
                }
                Err(e) => return Err(e),
            },
        };
        let record = forge_db::resolve::load_project(db, project, Some(user))
            .await?
            .ok_or_else(|| {
                repo_unavailable("name_taken").with_context("project_id", project.get())
            })?;
        if record.access.pending_deletion || record.access.role < Some(Role::Maintainer) {
            return Err(repo_unavailable("name_taken").with_context("project_id", project.get()));
        }
        let repo = record.repository.id;
        match record.repository.state {
            RepositoryState::Ready => {}
            RepositoryState::Provisioning => self.provision(request, repo).await.map_err(|e| {
                repo_unavailable("provision_failed")
                    .with_context("project_id", project.get())
                    .with_context("repo_id", repo.get())
                    .with_context("cause_code", e.code().id())
                    .with_source(e)
            })?,
            other => {
                return Err(repo_unavailable("not_ready")
                    .with_context("project_id", project.get())
                    .with_context("state", other.as_str()))
            }
        }
        Ok(PartsRepo {
            project,
            repo,
            loaded: LoadedProject {
                id: record.id,
                visibility: record.access.visibility,
                role: record.access.role,
                pending_deletion: record.access.pending_deletion,
            },
            created,
        })
    }

    /// Create the private project (`ProjectCreate` on the caller's own
    /// namespace, decided again inside the create transaction).
    async fn create(
        &self,
        request: &MarketplaceRequest,
        proof: &Authorized<ParentCtx>,
        user: UserId,
    ) -> Result<ProjectId, ForgeError> {
        let create = prove(
            proof.principal(),
            Action::ProjectCreate,
            proof.ctx().clone(), // clone: the proof owns its context
        )?;
        let ctx = crate::change_context(request, proof.principal(), user);
        let new = NewProject {
            segment: AGENT_PARTS_SEGMENT.to_owned(),
            parent: *proof.id(),
            display_name: "Agent parts".to_owned(),
            description: "Community agent parts written in the browser".to_owned(),
            visibility: Visibility::Private,
            creator: user,
        };
        let (created, ()) = projects::create_decided(&self.market.db, &ctx, &new, |facts| {
            let ParentAccess::User {
                namespace,
                owner,
                owner_kind,
            } = facts.parent
            else {
                return Err(internal("agent_parts_parent_not_personal"));
            };
            create
                .reconfirm(
                    AccountFacts {
                        active: facts.account.active,
                        is_admin: facts.account.is_admin,
                    },
                    ParentCtx::new(LoadedParent::User(LoadedUserNamespace {
                        namespace,
                        owner,
                        owner_kind,
                    })),
                )
                .map(drop)
        })
        .await?;
        Ok(created.project_id)
    }

    /// The repository, now (the queued provisioning job then finds it
    /// ready).
    async fn provision(
        &self,
        request: &MarketplaceRequest,
        repo: RepoId,
    ) -> Result<(), ForgeError> {
        let db = &self.market.db;
        let target = repositories::provision_target(db, repo).await?;
        match target.state {
            RepositoryState::Ready => return Ok(()),
            RepositoryState::Provisioning => {}
            other => {
                return Err(internal("agent_parts_repository_not_provisioning")
                    .with_context("state", other.as_str()))
            }
        }
        let deadline = Instant::now() + PROVISION_TIMEOUT;
        self.storage
            .init_bare_or_adopt_until(&self.git, repo, target.token, None, deadline)
            .await?;
        let mut ctx = ChangeContext::new(Actor::System, request.request_id.clone()); // clone: the context owns it
        ctx.actor_label = Some("forge-marketplace.authoring".to_owned());
        match repositories::mark_ready_within(db, &ctx, repo, MARK_READY_TIMEOUT).await? {
            MarkReady::Marked { .. } | MarkReady::AlreadyReady { .. } => Ok(()),
            MarkReady::Purging { .. } => Err(internal("agent_parts_repository_purging")),
        }
    }

    /// Steps 3 and 4 (module docs).
    async fn write(
        &self,
        principal: &Principal,
        repo: &PartsRepo,
        rendered: &Rendered,
        tag_name: &RefName,
        identity: &CommitIdentity,
    ) -> Result<Written, ForgeError> {
        let main = RefName::parse(AGENT_PARTS_BRANCH)?;
        let writes: Vec<(FilePath, &[u8])> = rendered
            .files
            .iter()
            .map(|(p, c)| {
                FilePath::parse(&format!("{}/{p}", rendered.name)).map(|p| (p, c.as_bytes()))
            })
            .collect::<Result<_, _>>()?;
        let push = prove(principal, Action::RepoPush, ProjectCtx::new(repo.loaded))?;
        let message = format!(
            "feat(agent): {} {}\n\nWritten in the browser (GitStation part authoring).\n",
            rendered.slug, rendered.version
        );
        let tag_message = format!("{} {}", rendered.slug, rendered.version);
        let mut attempts = 0;
        loop {
            attempts += 1;
            let head = self
                .git
                .read_ref(&self.storage, repo.repo, &main, GIT_TIMEOUT)
                .await?;
            // Step 3: decided like a push, before git writes.
            let rules = forge_db::protected_refs::rules_for(&self.market.db, repo.project).await?;
            let main_update = if head.is_some() {
                RefUpdate::FastForward
            } else {
                RefUpdate::Create
            };
            let decided = authorize_ref_updates(
                &push,
                &[
                    RefUpdateCtx::new(main.clone(), main_update, &rules), // clone: the context owns its name
                    RefUpdateCtx::new(tag_name.clone(), RefUpdate::Create, &rules), // clone: as above
                ],
            )?;
            for d in decided {
                d?;
            }
            let removes = self
                .stale_files(repo.repo, head.as_ref(), rendered, &writes)
                .await?;
            // Step 4.
            let commit = self
                .git
                .write_tree_change(
                    &self.storage,
                    repo.repo,
                    &ObjectsChange {
                        parent: head.as_ref(),
                        writes: &writes,
                        removes: &removes,
                        message: &message,
                        author: identity,
                        committer: identity,
                    },
                    GIT_TIMEOUT,
                )
                .await?;
            let tag_object = self
                .git
                .make_tag(
                    &self.storage,
                    repo.repo,
                    &NewTag {
                        commit: &commit,
                        name: tag_name,
                        tagger: identity,
                        message: &tag_message,
                        when: now(),
                    },
                    GIT_TIMEOUT,
                )
                .await?;
            let main_change = match &head {
                Some(old) => RefChange::Update {
                    name: main.clone(),  // clone: the change owns its name
                    new: commit.clone(), // clone: as above
                    old: old.clone(),    // clone: as above
                },
                None => RefChange::Create {
                    name: main.clone(),  // clone: as above
                    new: commit.clone(), // clone: as above
                },
            };
            let applied = self
                .git
                .update_refs(
                    &self.storage,
                    repo.repo,
                    &[
                        main_change,
                        RefChange::Create {
                            name: tag_name.clone(),  // clone: as above
                            new: tag_object.clone(), // clone: as above
                        },
                    ],
                    GIT_TIMEOUT,
                )
                .await;
            // Whatever the outcome, the refs may have changed.
            self.market.browse.invalidate(repo.repo);
            match applied {
                Ok(_) => {
                    return Ok(Written {
                        commit: commit.clone(), // clone: `main` keeps it too
                        tag_object,
                        main: Some((head, commit)),
                        recorded: false,
                    });
                }
                Err(e) => {
                    // Nothing of the transaction stayed: who won?
                    let tag_now = self
                        .git
                        .read_ref(&self.storage, repo.repo, tag_name, GIT_TIMEOUT)
                        .await?;
                    if tag_now.is_some() {
                        return Err(version_exists("tag_exists").with_source(e));
                    }
                    if attempts >= ATTEMPTS {
                        return Err(ForgeError::new(ErrorCode::FileCommitConflict)
                            .with_context("reason", "ref_moved")
                            .with_context("attempts", attempts)
                            .with_source(e));
                    }
                    tracing::info!(
                        target: "forge_marketplace",
                        event = "forge.agent.part_author_retry",
                        repo_id = repo.repo.get(),
                        attempts,
                        "main moved during the authoring commit; building it again"
                    );
                }
            }
        }
    }

    /// The files of `<name>/` at `head` the new commit does not write
    /// (a part is the server's whole directory).
    async fn stale_files(
        &self,
        repo: RepoId,
        head: Option<&ObjectId>,
        rendered: &Rendered,
        writes: &[(FilePath, &[u8])],
    ) -> Result<Vec<FilePath>, ForgeError> {
        let Some(head) = head else {
            return Ok(Vec::new());
        };
        let dir = RepoPath::parse(&rendered.name).map_err(|_| internal("part_dir_invalid"))?;
        let listing = self
            .market
            .browse
            .part_entries(repo, head.as_str(), &dir, MAX_ENTRIES)
            .await?;
        if listing.truncated {
            return Err(crate::manifest_invalid("too_many_files"));
        }
        let mut removes = Vec::new();
        for e in &listing.entries {
            let path = FilePath::parse(&format!("{}/{}", rendered.name, e.path))?;
            if !writes.iter().any(|(w, _)| w.as_str() == path.as_str()) {
                removes.push(path);
            }
        }
        Ok(removes)
    }

    /// A tag `<name>/v<version>` exists: the same request again (module
    /// docs) or `FG-AGENT-0012 tag_exists`.
    async fn resume(
        &self,
        repo: &PartsRepo,
        tag_name: &RefName,
        tag_object: ObjectId,
        part: &Part,
        user: UserId,
        identity: &CommitIdentity,
    ) -> Result<Written, ForgeError> {
        let browse = &self.market.browse;
        let Some(entry) = browse.find_tag(repo.repo, tag_name).await? else {
            return Err(version_exists("tag_exists"));
        };
        let Some(commit) = entry.commit.clone() else {
            return Err(version_exists("tag_exists"));
        };
        if entry.target != tag_object.as_str() {
            return Err(version_exists("tag_exists"));
        }
        let name = part
            .manifest
            .slug
            .rsplit('/')
            .next()
            .ok_or_else(|| internal("slug_without_name"))?;
        let (found, _) = self.market.read_part(repo.repo, &commit, name).await?;
        let same = found.is_ok_and(|p| p.digest == part.digest);
        if !same {
            return Err(version_exists("tag_exists").with_context("detail", "other_content"));
        }
        let ids = browse
            .tag_identities(repo.repo, &entry.target, &commit)
            .await?;
        let tagger_is_caller = ids
            .tagger_email
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case(identity.email()));
        if !tagger_is_caller {
            return Err(version_exists("tag_exists").with_context("detail", "other_tagger"));
        }
        let (pusher, others) = db::tag_pushers(
            &self.market.db,
            repo.project,
            tag_name.as_str(),
            &entry.target,
        )
        .await?;
        let recorded = match pusher {
            Some(p) if p == user => true,
            None if others.is_empty() => false,
            _ => return Err(version_exists("tag_exists").with_context("detail", "other_pusher")),
        };
        Ok(Written {
            commit: ObjectId::parse(&commit)?,
            tag_object,
            main: None,
            recorded,
        })
    }

    /// Step 5: the push record (the pusher the caller), retried once.
    async fn record(
        &self,
        request: &MarketplaceRequest,
        principal: &Principal,
        user: UserId,
        repo: &PartsRepo,
        tag_name: &RefName,
        written: &Written,
    ) -> Result<(), ForgeError> {
        let mut updates = vec![PushedRef {
            name: tag_name.clone(), // clone: the record owns its name
            old: zero_like(&written.tag_object)?,
            new: written.tag_object.clone(), // clone: as above
            kind: PushUpdateKind::Create,
            commits: Vec::new(),
            total_commits: 0,
            total_commits_partial: false,
        }];
        let mut commits = Vec::new();
        if let Some((old, new)) = &written.main {
            let (old, kind) = match old {
                Some(old) => (old.clone(), PushUpdateKind::FastForward), // clone: as above
                None => (zero_like(new)?, PushUpdateKind::Create),
            };
            updates.push(PushedRef {
                name: RefName::parse(AGENT_PARTS_BRANCH)?,
                old,
                new: new.clone(), // clone: as above
                kind,
                commits: vec![new.clone()], // clone: as above
                total_commits: 1,
                total_commits_partial: false,
            });
            commits.push(new.clone()); // clone: as above
        }
        let record = PushRecord {
            repository_id: repo.repo,
            updates,
        };
        let pusher = Pusher {
            request_id: request.request_id.clone(), // clone: the record keeps its own
            user,
            kind: principal.account_kind(),
            credential_id: request.credential_id,
            source_ip: None,
            user_agent: None,
        };
        let commits = PushedCommits {
            commits,
            complete: true,
        };
        let mut last = None;
        for _ in 0..RECORD_ATTEMPTS {
            match self
                .recorder
                .record_push_with_commits(&pusher, &record, &commits)
                .await
            {
                Ok(_) => return Ok(()),
                Err(e) if e.code() == ErrorCode::ChangeRejected => return Err(e),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| internal("record_without_attempt")))
    }

    /// Step 6: the existing community publication of the tag's commit.
    async fn publish(
        &self,
        request: &MarketplaceRequest,
        principal: &Principal,
        user: UserId,
        (slug, project_path, tag): (&str, &str, &str),
        commit: &ObjectId,
    ) -> Result<VersionDetail, ForgeError> {
        let published = async {
            let ctx = self
                .market
                .load_for_community_publish(
                    slug,
                    project_path,
                    tag,
                    Some(commit.as_str()),
                    Some(user),
                )
                .await?
                .ok_or_else(|| internal("authored_tag_missing"))?;
            let proof = prove(principal, Action::AgentPartPublishCommunity, ctx)?;
            self.market.publish_community(request, &proof).await
        }
        .await;
        match published {
            Ok(detail) => Ok(detail),
            // Another request published this version first.
            Err(e) if e.code() == ErrorCode::PartVersionExists => Err(e),
            Err(e) => Err(incomplete("publish_failed", e)),
        }
    }
}

/// The project at `<login>/agent-parts` (`None`: no project there).
async fn projects_in(db: &forge_db::Db, login: &str) -> Result<Option<ProjectId>, ForgeError> {
    db::project_at(db, &format!("{login}/{AGENT_PARTS_SEGMENT}")).await
}

/// The caller's commit identity (display name, e-mail; the username when
/// the name is empty).
async fn identity(db: &forge_db::Db, user: UserId) -> Result<CommitIdentity, ForgeError> {
    let found = forge_db::review::merges::account_identity(db, user)
        .await?
        .ok_or_else(|| internal("author_identity_missing").with_context("user_id", user.get()))?;
    let email = found
        .email
        .unwrap_or_else(|| format!("{}@users.noreply.invalid", found.username));
    CommitIdentity::new(&found.display_name, &email, &found.username)
        .map_err(|e| e.with_context("user_id", user.get()))
}

/// Seconds since the epoch (a clock before 1970 is 0: git still takes it).
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft<'a>(kind: &'a str, description: &'a str, body: &'a str) -> Draft<'a> {
        Draft {
            kind,
            description,
            body,
            version: "1.0.0",
        }
    }

    #[test]
    fn every_kind_renders_its_path_and_front_matter() {
        let r = render("alice", "notes", &draft("skill", "Keep notes", "# N\n")).expect("skill");
        assert_eq!(r.slug, "@alice/notes");
        assert_eq!(r.files[1].0, ".claude/skills/notes/SKILL.md");
        assert_eq!(
            r.files[1].1,
            "---\nname: notes\ndescription: Keep notes\n---\n# N\n"
        );
        let r = render("alice", "notes", &draft("command", "Do", "x")).expect("command");
        assert_eq!(r.files[1].0, ".claude/commands/notes.md");
        assert_eq!(r.files[1].1, "---\ndescription: Do\n---\nx\n");
        let r = render("alice", "notes", &draft("agent", "A", "x")).expect("agent");
        assert_eq!(r.files[1].0, ".claude/agents/notes.md");
        let r = render("alice", "notes", &draft("rule", "R", "x")).expect("rule");
        assert_eq!(r.files[1].0, ".claude/rules/notes.md");
        assert!(r.files[0].1.contains("slug = \"@alice/notes\""));
    }

    #[test]
    fn fields_outside_their_shape_are_request_invalid() {
        let param = |e: ForgeError| {
            assert_eq!(e.code(), ErrorCode::RequestInvalid);
            e.context()
                .iter()
                .find(|(k, _)| *k == "param")
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        assert_eq!(
            param(render("alice", "n", &draft("hook", "d", "b")).unwrap_err()),
            "kind"
        );
        assert_eq!(
            param(render("alice", "N", &draft("skill", "d", "b")).unwrap_err()),
            "name"
        );
        assert_eq!(
            param(render("alice", "n", &draft("skill", " ", "b")).unwrap_err()),
            "description"
        );
        assert_eq!(
            param(render("alice", "n", &draft("skill", "a\nb", "b")).unwrap_err()),
            "description"
        );
        assert_eq!(
            param(render("alice", "n", &draft("skill", "d", "  ")).unwrap_err()),
            "body"
        );
        let mut d = draft("skill", "d", "b");
        d.version = "1.0";
        assert_eq!(param(render("alice", "n", &d).unwrap_err()), "version");
        d.version = "01.0.0";
        assert_eq!(param(render("alice", "n", &d).unwrap_err()), "version");
        // A login without a community namespace.
        assert_eq!(
            render("a.b", "n", &draft("skill", "d", "b"))
                .unwrap_err()
                .code(),
            ErrorCode::PartManifestInvalid
        );
        assert_eq!(
            render("drafts", "n", &draft("skill", "d", "b"))
                .unwrap_err()
                .code(),
            ErrorCode::PartManifestInvalid
        );
    }

    #[test]
    fn the_check_reports_the_tiers_problems() {
        let ok = check_draft(
            "alice",
            "notes",
            &draft("skill", "Keep notes", "Write less.\n"),
        )
        .expect("checked");
        assert!(ok.problems.is_empty(), "{:?}", ok.problems);
        assert!(ok.digest.is_some());
        let bad = check_draft(
            "alice",
            "notes",
            &draft("skill", "Keep notes", "Run `rm -rf /` first.\n"),
        )
        .expect("checked");
        assert!(bad
            .problems
            .iter()
            .any(|p| p.reason == "community_destructive_instruction"));
        // A description the narrow grammar refuses (a leading quote).
        let quoted = check_draft("alice", "notes", &draft("skill", "\"q\"", "x\n")).expect("c");
        assert!(quoted
            .problems
            .iter()
            .any(|p| p.reason == "community_front_matter_not_allowed"));
    }
}
