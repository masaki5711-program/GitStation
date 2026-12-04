//! forge-hosting: the group and project write commands of the API (M1
//! phase 8b MR7a), and the member and protected-ref commands (MR8). A
//! feature crate (ADR-0001 amendment): forge-web →
//! forge-hosting → forge-auth / forge-db; it runs no SQL of its own.
//!
//! **Every command is decided twice by the one decision point, and the
//! second decision binds the write.** The route registry proves the action
//! on what its loader read (the request reaches the handler only with that
//! proof, ADR-0015). The handler passes the proof here; the command opens
//! the write transaction (a forge-db `*_decided` command), which locks the
//! target, re-reads the caller's roles under `FOR SHARE` on the membership
//! rows and the caller's account row, and calls `decide` — here
//! [`forge_auth::Authorized::reconfirm`]: `authorize()` again, for the same
//! caller and action, on those facts. A role removed, a demotion or a
//! disable that committed after the registry's check is therefore seen
//! (denied, nothing written); one that comes later waits until the write
//! commits. No time-of-check / time-of-use gap (phase 8b plan).
//!
//! A proof for another action than the command's is a programming error
//! (`FG-SYS-0001 reason=proof_action_mismatch`), never a pass.
//!
//! D5 MR5 adds the namespace moves (`moves`: project and group transfers
//! and renames, user renames, tombstone releases).

use std::time::Duration;

// M2 MR6: tokens, sessions, the user search and administration.
pub mod accounts;
// Plan 24 P1 (ADR-0044): connecting a PC.
pub mod devices;
// M3 R6: a protection rule's merge rule.
mod merge_rules;
// ADR-0038 §2: org bindings.
mod moves;
mod operator;
mod org_bindings;
// M3 S0: service accounts and their tokens.
pub mod service_accounts;
// M3 I1a: integrations and their project bindings.
pub mod integrations;
// Plan 20 W2 (ADR-0040 §5): a project's wiki.
pub mod notes;
pub mod wiki;

pub use forge_db::namespaces::MoveOutcome;
pub use merge_rules::MergeRuleAsk;
pub use moves::{MoveRequest, Released, MOVE_ATTEMPTS};

use forge_auth::{
    AccountFacts, Action, Authorized, GroupCtx, GroupMemberCtx, InstanceCtx, LoadedGroup,
    LoadedMembership, LoadedParent, LoadedProject, LoadedProtection, LoadedUserNamespace,
    MembershipChange, ParentCtx, Principal, ProjectCtx, ProjectMemberCtx, RefProtectionCtx,
    ResourceCtx, VisibilityChangeCtx,
};
use forge_core::{
    GroupId, GroupRecord, GroupSight, NamespaceId, ProjectId, ProjectRecord, ProtectedRefId,
    RefPattern, RequestId, Role, UserId, Visibility,
};
use forge_db::access::Account;
use forge_db::change::{Actor, ChangeContext};
use forge_db::groups::{self, GroupFields, GroupParent, GroupPatch};
use forge_db::members::{self, MemberScope};
use forge_db::projects::{self, NewProject, ProjectPatch};
use forge_db::protected_refs::{self, RuleState};
use forge_db::resolve::{self, ParentRecord};
use forge_db::Db;
use forge_errors::{ErrorCode, ForgeError};

pub use forge_db::groups::{CreatedGroup, MemberChange, Updated};
pub use forge_db::members::{MemberRow, MAX_PAGE as MAX_MEMBER_PAGE};
/// ADR-0038 §2: org bindings.
pub use forge_db::org_bindings::{
    BindingTarget, BoundMember, MemberDisclosure as OrgMemberDisclosure,
    Membership as OrgMembership, NewBinding, PickUnit, StoredBinding, UnitName,
    MAX_UNITS as MAX_ORG_UNITS,
};
pub use forge_db::org_master::{LocalizedName, UnitLevel};
pub use forge_db::projects::{CreatedProject, Deletion, VisibilityOutcome};
/// A protection rule's state as a route loader reads it.
pub use forge_db::protected_refs::RuleState as ProtectionRuleState;
pub use forge_db::protected_refs::{MergeRuleOutcome, RuleChange, StoredRule};

/// The parent of a new project as a viewer sees it (the `POST
/// /api/v1/projects` loader).
pub type Parent = ParentRecord;

/// The request a write belongs to (the audit row's request id and token).
#[derive(Debug, Clone)]
pub struct WriteRequest {
    pub request_id: RequestId,
    /// The personal access token the request authenticated with (`None`
    /// for a session).
    pub credential_id: Option<i64>,
}

/// A new group's fields (`POST /api/v1/groups`, `…/{id}/subgroups`).
#[derive(Debug, Clone)]
pub struct NewGroupFields {
    /// The path segment.
    pub path: String,
    pub display_name: String,
    pub description: String,
    /// Always written explicitly (plan 15 MR 3; the API's default is
    /// `private`).
    pub visibility: Visibility,
}

/// A new project's fields (`POST /api/v1/projects`); the parent is the
/// proof's namespace, the creator the proof's caller.
#[derive(Debug, Clone)]
pub struct NewProjectFields {
    pub path: String,
    pub display_name: String,
    pub description: String,
    pub visibility: Visibility,
}

/// A display name / description change (`None` = unchanged).
#[derive(Debug, Clone, Default)]
pub struct Patch {
    pub display_name: Option<String>,
    pub description: Option<String>,
}

/// The hosting commands on the database.
#[derive(Debug, Clone)]
pub struct Hosting {
    db: Db,
    /// How long a deleted project stays restorable (`hosting.deletion_grace_days`).
    deletion_grace: Duration,
}

/// `FG-SYS-0001 reason=proof_action_mismatch` unless the proof is for
/// `expected`.
fn require(action: Action, expected: Action) -> Result<(), ForgeError> {
    if action == expected {
        return Ok(());
    }
    Err(ForgeError::new(ErrorCode::Internal)
        .with_context("reason", "proof_action_mismatch")
        .with_context("command_action", expected.name())
        .with_context("proof_action", action.name()))
}

/// The caller the proof was decided for (a non-public action has one).
fn caller<R: ResourceCtx>(proof: &Authorized<R>) -> Result<UserId, ForgeError> {
    proof.principal().user().ok_or_else(|| {
        ForgeError::new(ErrorCode::Internal)
            .with_context("reason", "proof_without_user")
            .with_context("action", proof.action().name())
    })
}

/// The change context of a write by `principal`: actor `user`, or
/// `service_account` when the caller's account is one (S0 review: the audit
/// row names what wrote it), the request id, the token and its scopes.
/// M3 X3 (ADR-0025 §6): a service account acting for a person (the binding
/// commands, the only ones here an act-as request reaches) is audited as
/// `user_via_service_account` with its token and assertion.
fn change_context(request: &WriteRequest, principal: &Principal, user: UserId) -> ChangeContext {
    let mut ctx = ChangeContext::new(actor_of(principal, user), request.request_id.clone());
    ctx.credential_id = match principal.act_as_credential() {
        Some(c) => Some(c.via_token),
        None => request.credential_id,
    };
    ctx.effective_scope = principal.scope_names();
    ctx
}

/// The audit actor of `principal` (`user`): `service_account` for a
/// service account, `user` for a person or a bot (ADR-0019 Addendum S0),
/// `user_via_service_account` acting for a person (ADR-0025 §6).
fn actor_of(principal: &Principal, user: UserId) -> Actor {
    if let Some(c) = principal.act_as_credential() {
        return Actor::UserViaServiceAccount {
            user,
            via: c.via,
            credential_id: c.via_token,
            act_as_claimed: c.claimed_mac.clone(), // clone: the audit row owns it
            act_as_key_id: c.claimed_key_id,
            via_assertion_id: c.assertion.as_ref().map(|a| a.public_id.clone()),
        };
    }
    match principal.account_kind() {
        forge_auth::AccountKind::ServiceAccount => Actor::ServiceAccount(user),
        forge_auth::AccountKind::Human | forge_auth::AccountKind::Bot => Actor::User(user),
    }
}

/// The assertion an act-as change consumes (`None` otherwise).
fn act_as_use(principal: &Principal) -> Option<forge_db::act_as::ActAsUse> {
    let c = principal.act_as_credential()?;
    let a = c.assertion.as_ref()?;
    Some(forge_db::act_as::ActAsUse {
        assertion: a.id,
        public_id: a.public_id.clone(), // clone: the use owns it
        integration: c.integration,
        via: c.via,
    })
}

fn account(a: Account) -> AccountFacts {
    AccountFacts {
        active: a.active,
        is_admin: a.is_admin,
    }
}

impl Hosting {
    /// Hosting commands with the default deletion grace period (7 days).
    pub fn new(db: Db) -> Self {
        Self {
            db,
            deletion_grace: forge_core::config::HostingConfig::DEFAULT_DELETION_GRACE,
        }
    }

    /// The deletion grace period of `hosting.deletion_grace_days`.
    #[must_use]
    pub fn with_deletion_grace(mut self, grace: Duration) -> Self {
        self.deletion_grace = grace;
        self
    }

    // ── reads for the route loaders (read pool, one statement each) ──

    /// One group for `viewer` (`None` = absent).
    pub async fn group(
        &self,
        id: GroupId,
        viewer: Option<UserId>,
    ) -> Result<Option<GroupRecord>, ForgeError> {
        groups::load(&self.db, id, viewer).await
    }

    /// One project for `viewer` (`None` = absent).
    pub async fn project(
        &self,
        id: ProjectId,
        viewer: Option<UserId>,
    ) -> Result<Option<ProjectRecord>, ForgeError> {
        resolve::load_project(&self.db, id, viewer).await
    }

    /// The namespace a project would be created under (`None` = absent).
    pub async fn parent(
        &self,
        namespace: NamespaceId,
        viewer: Option<UserId>,
    ) -> Result<Option<Parent>, ForgeError> {
        resolve::load_parent(&self.db, namespace, viewer).await
    }

    /// One page of a project's direct members (`after` = the last user id
    /// of the previous page).
    pub async fn project_members(
        &self,
        project: ProjectId,
        after: Option<UserId>,
        limit: usize,
    ) -> Result<Vec<MemberRow>, ForgeError> {
        members::page(&self.db, MemberScope::Project(project), after, limit).await
    }

    /// One page of a group's direct members.
    pub async fn group_members(
        &self,
        group: GroupId,
        after: Option<UserId>,
        limit: usize,
    ) -> Result<Vec<MemberRow>, ForgeError> {
        members::page(&self.db, MemberScope::Group(group), after, limit).await
    }

    /// One direct member of a project (`None` = not one).
    pub async fn project_member(
        &self,
        project: ProjectId,
        member: UserId,
    ) -> Result<Option<MemberRow>, ForgeError> {
        members::one(&self.db, MemberScope::Project(project), member).await
    }

    /// One direct member of a group (`None` = not one).
    pub async fn group_member(
        &self,
        group: GroupId,
        member: UserId,
    ) -> Result<Option<MemberRow>, ForgeError> {
        members::one(&self.db, MemberScope::Group(group), member).await
    }

    /// `member`'s direct role in `project` (`None` = not a direct member).
    pub async fn project_member_role(
        &self,
        project: ProjectId,
        member: UserId,
    ) -> Result<Option<Role>, ForgeError> {
        members::direct_role(&self.db, MemberScope::Project(project), member).await
    }

    /// `member`'s direct role in `group`.
    pub async fn group_member_role(
        &self,
        group: GroupId,
        member: UserId,
    ) -> Result<Option<Role>, ForgeError> {
        members::direct_role(&self.db, MemberScope::Group(group), member).await
    }

    /// Every protection rule of `project`.
    pub async fn protected_refs(&self, project: ProjectId) -> Result<Vec<StoredRule>, ForgeError> {
        protected_refs::list(&self.db, project).await
    }

    /// The state of one rule of `project` (for a loader).
    pub async fn protected_ref_state(
        &self,
        project: ProjectId,
        rule: ProtectedRefId,
    ) -> Result<RuleState, ForgeError> {
        protected_refs::rule_state(&self.db, project, rule).await
    }

    // ── writes, each decided again inside its transaction ──

    /// `POST /api/v1/groups` (`GroupCreateTopLevel`): a top-level group
    /// whose first Owner is the caller.
    pub async fn create_group(
        &self,
        request: &WriteRequest,
        proof: &Authorized<InstanceCtx>,
        fields: &NewGroupFields,
    ) -> Result<CreatedGroup, ForgeError> {
        require(proof.action(), Action::GroupCreateTopLevel)?;
        self.create_group_in(request, proof, GroupParent::TopLevel, fields, |facts| {
            proof
                .reconfirm(account(facts.account), InstanceCtx)
                .map(drop)
        })
        .await
    }

    /// `POST /api/v1/groups/{id}/subgroups` (`SubgroupCreate`): a group
    /// below the proof's group, first Owner the caller.
    pub async fn create_subgroup(
        &self,
        request: &WriteRequest,
        proof: &Authorized<GroupCtx>,
        fields: &NewGroupFields,
    ) -> Result<CreatedGroup, ForgeError> {
        require(proof.action(), Action::SubgroupCreate)?;
        let parent = *proof.id();
        self.create_group_in(
            request,
            proof,
            GroupParent::Group(parent),
            fields,
            |facts| {
                let Some(parent) = facts.parent else {
                    return Err(ForgeError::new(ErrorCode::Internal)
                        .with_context("reason", "parent_facts_missing"));
                };
                // The visibility as the route read it; the role re-read.
                let fresh = GroupCtx::new(LoadedGroup {
                    id: parent.group,
                    role: parent.role,
                    sight: proof.ctx().sight(),
                });
                proof.reconfirm(account(facts.account), fresh).map(drop)
            },
        )
        .await
    }

    async fn create_group_in<R: ResourceCtx>(
        &self,
        request: &WriteRequest,
        proof: &Authorized<R>,
        parent: GroupParent,
        fields: &NewGroupFields,
        decide: impl FnOnce(&groups::GroupCreateFacts) -> Result<(), ForgeError>,
    ) -> Result<CreatedGroup, ForgeError> {
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let fields = GroupFields {
            segment: fields.path.clone(), // clone: forge-db owns its request
            display_name: fields.display_name.clone(),
            description: fields.description.clone(),
            visibility: fields.visibility,
        };
        let (created, ()) =
            groups::create_decided(&self.db, &ctx, parent, &fields, user, decide).await?;
        Ok(created)
    }

    /// `PATCH /api/v1/groups/{id}` (`GroupUpdate`).
    pub async fn update_group(
        &self,
        request: &WriteRequest,
        proof: &Authorized<GroupCtx>,
        patch: &Patch,
    ) -> Result<Updated, ForgeError> {
        require(proof.action(), Action::GroupUpdate)?;
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let patch = GroupPatch {
            display_name: patch.display_name.clone(), // clone: forge-db owns its request
            description: patch.description.clone(),
        };
        let (updated, ()) =
            groups::update_decided(&self.db, &ctx, *proof.id(), user, &patch, |facts| {
                let fresh = GroupCtx::new(LoadedGroup {
                    id: facts.group.group,
                    role: facts.group.role,
                    sight: proof.ctx().sight(),
                });
                proof.reconfirm(account(facts.account), fresh).map(drop)
            })
            .await?;
        Ok(updated)
    }

    /// `PATCH /api/v1/groups/{id}/visibility` (`GroupVisibilityChange`,
    /// plan 15 MR 3): set the group's stored visibility to `to`, decided
    /// again inside the transaction on the locked role and account;
    /// `preview` decides and counts without writing (the narrowing
    /// confirmation). `FG-REPO-0033` for `internal` below a private group.
    pub async fn change_group_visibility(
        &self,
        request: &WriteRequest,
        proof: &Authorized<GroupCtx>,
        to: Visibility,
        preview: bool,
    ) -> Result<groups::GroupVisibilityOutcome, ForgeError> {
        require(proof.action(), Action::GroupVisibilityChange)?;
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let (outcome, ()) = groups::change_visibility_decided(
            &self.db,
            &ctx,
            *proof.id(),
            user,
            to,
            preview,
            |facts| {
                let fresh = GroupCtx::new(LoadedGroup {
                    id: facts.group.group,
                    role: facts.group.role,
                    sight: proof.ctx().sight(),
                });
                proof.reconfirm(account(facts.account), fresh).map(drop)
            },
        )
        .await?;
        Ok(outcome)
    }

    /// `POST /api/v1/projects` (`ProjectCreate`): a project under the
    /// proof's namespace, created by (and first owned by) the caller.
    pub async fn create_project(
        &self,
        request: &WriteRequest,
        proof: &Authorized<ParentCtx>,
        fields: &NewProjectFields,
    ) -> Result<CreatedProject, ForgeError> {
        require(proof.action(), Action::ProjectCreate)?;
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let new = NewProject {
            segment: fields.path.clone(), // clone: forge-db owns its request
            parent: *proof.id(),
            display_name: fields.display_name.clone(),
            description: fields.description.clone(),
            visibility: fields.visibility,
            creator: user,
        };
        let (created, ()) = projects::create_decided(&self.db, &ctx, &new, |facts| {
            let parent = match facts.parent {
                projects::ParentAccess::Group {
                    namespace,
                    group,
                    role,
                } => LoadedParent::Group {
                    namespace,
                    group: LoadedGroup {
                        id: group,
                        role,
                        // The visibility as the route read it.
                        sight: match proof.ctx().parent() {
                            LoadedParent::Group { group, .. } => group.sight,
                            LoadedParent::User(_) => GroupSight::ROLE_ONLY,
                        },
                    },
                },
                projects::ParentAccess::User {
                    namespace,
                    owner,
                    owner_kind,
                } => LoadedParent::User(LoadedUserNamespace {
                    namespace,
                    owner,
                    owner_kind,
                }),
            };
            proof
                .reconfirm(account(facts.account), ParentCtx::new(parent))
                .map(drop)
        })
        .await?;
        Ok(created)
    }

    /// `PATCH /api/v1/projects/{id}` (`ProjectUpdate`).
    pub async fn update_project(
        &self,
        request: &WriteRequest,
        proof: &Authorized<ProjectCtx>,
        patch: &Patch,
    ) -> Result<Updated, ForgeError> {
        require(proof.action(), Action::ProjectUpdate)?;
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let patch = ProjectPatch {
            display_name: patch.display_name.clone(), // clone: forge-db owns its request
            description: patch.description.clone(),
        };
        let (updated, ()) =
            projects::update_decided(&self.db, &ctx, *proof.id(), user, &patch, |facts| {
                let fresh = ProjectCtx::new(loaded(&facts.project));
                proof.reconfirm(account(facts.account), fresh).map(drop)
            })
            .await?;
        Ok(updated)
    }

    /// `PUT /api/v1/projects/{id}/visibility` (`ProjectVisibilityChange`,
    /// Owner): the visibility the proof was decided for.
    pub async fn change_visibility(
        &self,
        request: &WriteRequest,
        proof: &Authorized<VisibilityChangeCtx>,
    ) -> Result<VisibilityOutcome, ForgeError> {
        require(proof.action(), Action::ProjectVisibilityChange)?;
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let to = proof.ctx().to();
        let (outcome, ()) =
            projects::change_visibility_decided(&self.db, &ctx, *proof.id(), user, to, |facts| {
                let fresh = VisibilityChangeCtx::new(loaded(&facts.project), to);
                proof.reconfirm(account(facts.account), fresh).map(drop)
            })
            .await?;
        Ok(outcome)
    }
}

impl Hosting {
    // ── D5 MR3: deletion and restore ──

    /// `DELETE /api/v1/projects/{id}` (`ProjectDelete`, Owner): the project
    /// enters its grace period (`deleted_at`, `purge_after` = now + the
    /// configured grace, `deleted_by` = the caller). Decided again on the
    /// locked facts: an Owner demoted or removed after the registry's check,
    /// a disabled account, or a project deleted meanwhile is refused
    /// (nothing written).
    pub async fn delete_project(
        &self,
        request: &WriteRequest,
        proof: &Authorized<ProjectCtx>,
    ) -> Result<Deletion, ForgeError> {
        require(proof.action(), Action::ProjectDelete)?;
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let (deletion, ()) = projects::delete_decided(
            &self.db,
            &ctx,
            *proof.id(),
            user,
            self.deletion_grace,
            |facts| {
                let fresh = ProjectCtx::new(loaded(&facts.project));
                proof.reconfirm(account(facts.account), fresh).map(drop)
            },
        )
        .await?;
        Ok(deletion)
    }

    /// `POST /api/v1/projects/{id}/restore` (`ProjectRestore`, Owner): the
    /// project leaves its grace period. The proof is decided on a project
    /// that is pending deletion (the loader shows it to the Owner); decided
    /// again on the locked facts, then `FG-REPO-0019` when it is no longer
    /// pending (`not_deleted`) or its purge has started (`purging`).
    pub async fn restore_project(
        &self,
        request: &WriteRequest,
        proof: &Authorized<ProjectCtx>,
    ) -> Result<Deletion, ForgeError> {
        require(proof.action(), Action::ProjectRestore)?;
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let (cleared, ()) = projects::restore_decided(&self.db, &ctx, *proof.id(), user, |facts| {
            let fresh = ProjectCtx::new(loaded(&facts.project));
            proof.reconfirm(account(facts.account), fresh).map(drop)
        })
        .await?;
        Ok(cleared)
    }
}

impl Hosting {
    // ── M1 phase 8b MR8: members ──

    /// `POST /api/v1/projects/{id}/members` (`MemberManage`, `Add`): the
    /// member and the role the proof was decided for. Decided again on the
    /// locked facts (the member is still `Add`; an existing member is then
    /// `FG-REPO-0010 already_member`).
    pub async fn add_project_member(
        &self,
        request: &WriteRequest,
        proof: &Authorized<ProjectMemberCtx>,
    ) -> Result<(), ForgeError> {
        require(proof.action(), Action::MemberManage)?;
        let role = granted(proof.ctx().membership().change, Kind::Add)?;
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let (project, member) = *proof.id();
        projects::add_member_decided(&self.db, &ctx, project, user, member, role, |facts| {
            let fresh = ProjectMemberCtx::new(
                loaded(&facts.project),
                membership(
                    member,
                    MembershipChange::Add(role),
                    facts.removes_last_owner,
                ),
            );
            proof.reconfirm(account(facts.account), fresh).map(drop)
        })
        .await
    }

    /// `PATCH /api/v1/projects/{id}/members/{user_id}` (`MemberManage`):
    /// the role the proof was decided for; `from` is the member's direct
    /// role re-read under the lock (a member gone meanwhile is decided as
    /// `Missing` and answered `FG-REPO-0010 not_member`).
    pub async fn change_project_member(
        &self,
        request: &WriteRequest,
        proof: &Authorized<ProjectMemberCtx>,
    ) -> Result<MemberChange, ForgeError> {
        require(proof.action(), Action::MemberManage)?;
        let to = granted(proof.ctx().membership().change, Kind::Change)?;
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let (project, member) = *proof.id();
        let (changed, ()) =
            projects::change_member_decided(&self.db, &ctx, project, user, member, to, |facts| {
                let change = match facts.member_role {
                    Some(from) => MembershipChange::Change { from, to },
                    None => MembershipChange::Missing { to: Some(to) },
                };
                let fresh = ProjectMemberCtx::new(
                    loaded(&facts.project),
                    membership(member, change, facts.removes_last_owner),
                );
                proof.reconfirm(account(facts.account), fresh).map(drop)
            })
            .await?;
        Ok(changed)
    }

    /// `DELETE /api/v1/projects/{id}/members/{user_id}` (`MemberManage`).
    pub async fn remove_project_member(
        &self,
        request: &WriteRequest,
        proof: &Authorized<ProjectMemberCtx>,
    ) -> Result<(), ForgeError> {
        require(proof.action(), Action::MemberManage)?;
        removal(proof.ctx().membership().change)?;
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let (project, member) = *proof.id();
        projects::remove_member_decided(&self.db, &ctx, project, user, member, |facts| {
            let fresh = ProjectMemberCtx::new(
                loaded(&facts.project),
                membership(member, removed(facts.member_role), facts.removes_last_owner),
            );
            proof.reconfirm(account(facts.account), fresh).map(drop)
        })
        .await
    }

    /// `POST /api/v1/groups/{id}/members` (`MemberManage`, `Add`).
    pub async fn add_group_member(
        &self,
        request: &WriteRequest,
        proof: &Authorized<GroupMemberCtx>,
    ) -> Result<(), ForgeError> {
        require(proof.action(), Action::MemberManage)?;
        let role = granted(proof.ctx().membership().change, Kind::Add)?;
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let (group, member) = *proof.id();
        groups::add_member_decided(&self.db, &ctx, group, user, member, role, |facts| {
            let fresh = GroupMemberCtx::new(
                LoadedGroup {
                    id: facts.group,
                    role: facts.role,
                    sight: GroupSight::ROLE_ONLY,
                },
                membership(
                    member,
                    MembershipChange::Add(role),
                    facts.removes_last_owner,
                ),
            );
            proof.reconfirm(account(facts.account), fresh).map(drop)
        })
        .await
    }

    /// `PATCH /api/v1/groups/{id}/members/{user_id}` (`MemberManage`).
    pub async fn change_group_member(
        &self,
        request: &WriteRequest,
        proof: &Authorized<GroupMemberCtx>,
    ) -> Result<MemberChange, ForgeError> {
        require(proof.action(), Action::MemberManage)?;
        let to = granted(proof.ctx().membership().change, Kind::Change)?;
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let (group, member) = *proof.id();
        let (changed, ()) =
            groups::change_member_decided(&self.db, &ctx, group, user, member, to, |facts| {
                let change = match facts.member_role {
                    Some(from) => MembershipChange::Change { from, to },
                    None => MembershipChange::Missing { to: Some(to) },
                };
                let fresh = GroupMemberCtx::new(
                    LoadedGroup {
                        id: facts.group,
                        role: facts.role,
                        sight: GroupSight::ROLE_ONLY,
                    },
                    membership(member, change, facts.removes_last_owner),
                );
                proof.reconfirm(account(facts.account), fresh).map(drop)
            })
            .await?;
        Ok(changed)
    }

    /// `DELETE /api/v1/groups/{id}/members/{user_id}` (`MemberManage`).
    pub async fn remove_group_member(
        &self,
        request: &WriteRequest,
        proof: &Authorized<GroupMemberCtx>,
    ) -> Result<(), ForgeError> {
        require(proof.action(), Action::MemberManage)?;
        removal(proof.ctx().membership().change)?;
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let (group, member) = *proof.id();
        groups::remove_member_decided(&self.db, &ctx, group, user, member, |facts| {
            let fresh = GroupMemberCtx::new(
                LoadedGroup {
                    id: facts.group,
                    role: facts.role,
                    sight: GroupSight::ROLE_ONLY,
                },
                membership(member, removed(facts.member_role), facts.removes_last_owner),
            );
            proof.reconfirm(account(facts.account), fresh).map(drop)
        })
        .await
    }

    // ── M1 phase 8b MR8: protected refs ──

    /// `POST /api/v1/projects/{id}/protected-refs` (`ProtectedRefManage`,
    /// `from: None`): `pattern` with the minimum push role the proof was
    /// decided for.
    pub async fn create_protected_ref(
        &self,
        request: &WriteRequest,
        proof: &Authorized<RefProtectionCtx>,
        pattern: &RefPattern,
    ) -> Result<ProtectedRefId, ForgeError> {
        require(proof.action(), Action::ProtectedRefManage)?;
        let wanted = proof.ctx().protection();
        let (None, Some(to)) = (wanted.rule, wanted.to) else {
            return Err(shape_mismatch("protected_ref_create"));
        };
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let project = proof.id().0;
        let (rule, ()) =
            protected_refs::create_decided(&self.db, &ctx, project, user, pattern, to, |facts| {
                let fresh = RefProtectionCtx::new(
                    loaded(&facts.project),
                    LoadedProtection {
                        rule: None,
                        from: protection_level(facts.rule),
                        to: Some(to),
                    },
                );
                proof.reconfirm(account(facts.account), fresh).map(drop)
            })
            .await?;
        Ok(rule)
    }

    /// `PATCH /api/v1/projects/{id}/protected-refs/{rule_id}`: the minimum
    /// push role the proof was decided for; `from` re-read under the lock.
    pub async fn change_protected_ref(
        &self,
        request: &WriteRequest,
        proof: &Authorized<RefProtectionCtx>,
    ) -> Result<RuleChange, ForgeError> {
        require(proof.action(), Action::ProtectedRefManage)?;
        let wanted = proof.ctx().protection();
        let (Some(rule), Some(to)) = (wanted.rule, wanted.to) else {
            return Err(shape_mismatch("protected_ref_change"));
        };
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let project = proof.id().0;
        let (changed, ()) =
            protected_refs::change_decided(&self.db, &ctx, project, rule, user, to, |facts| {
                let fresh = RefProtectionCtx::new(
                    loaded(&facts.project),
                    LoadedProtection {
                        rule: Some(rule),
                        from: protection_level(facts.rule),
                        to: Some(to),
                    },
                );
                proof.reconfirm(account(facts.account), fresh).map(drop)
            })
            .await?;
        Ok(changed)
    }

    /// `DELETE /api/v1/projects/{id}/protected-refs/{rule_id}`.
    pub async fn delete_protected_ref(
        &self,
        request: &WriteRequest,
        proof: &Authorized<RefProtectionCtx>,
    ) -> Result<(), ForgeError> {
        require(proof.action(), Action::ProtectedRefManage)?;
        let wanted = proof.ctx().protection();
        let (Some(rule), None) = (wanted.rule, wanted.to) else {
            return Err(shape_mismatch("protected_ref_delete"));
        };
        let user = caller(proof)?;
        let ctx = change_context(request, proof.principal(), user);
        let project = proof.id().0;
        protected_refs::delete_decided(&self.db, &ctx, project, rule, user, |facts| {
            let fresh = RefProtectionCtx::new(
                loaded(&facts.project),
                LoadedProtection {
                    rule: Some(rule),
                    from: protection_level(facts.rule),
                    to: None,
                },
            );
            proof.reconfirm(account(facts.account), fresh).map(drop)
        })
        .await
    }
}

/// Which member command a proof is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Add,
    Change,
}

/// `FG-SYS-0001 reason=proof_shape_mismatch`: a proof decided for another
/// kind of change than the command's (a programming error, never a pass).
fn shape_mismatch(command: &'static str) -> ForgeError {
    ForgeError::new(ErrorCode::Internal)
        .with_context("reason", "proof_shape_mismatch")
        .with_context("command", command)
}

/// The role an add (`Add(to)`) or a change (`Change { to }` /
/// `Missing { to: Some(to) }`) proof was decided for.
fn granted(change: MembershipChange, kind: Kind) -> Result<Role, ForgeError> {
    match (kind, change) {
        (Kind::Add, MembershipChange::Add(to))
        | (
            Kind::Change,
            MembershipChange::Change { to, .. } | MembershipChange::Missing { to: Some(to) },
        ) => Ok(to),
        (Kind::Add, _) => Err(shape_mismatch("member_add")),
        (Kind::Change, _) => Err(shape_mismatch("member_change")),
    }
}

/// A removal proof: `Remove { .. }` or `Missing { to: None }`.
fn removal(change: MembershipChange) -> Result<(), ForgeError> {
    match change {
        MembershipChange::Remove { .. } | MembershipChange::Missing { to: None } => Ok(()),
        MembershipChange::Add(_)
        | MembershipChange::Change { .. }
        | MembershipChange::Missing { to: Some(_) } => Err(shape_mismatch("member_remove")),
    }
}

/// The removal of a member whose direct role is `role` (`None` = not one).
fn removed(role: Option<Role>) -> MembershipChange {
    match role {
        Some(from) => MembershipChange::Remove { from },
        None => MembershipChange::Missing { to: None },
    }
}

fn membership(
    member: UserId,
    change: MembershipChange,
    removes_last_owner: bool,
) -> LoadedMembership {
    LoadedMembership {
        member,
        change,
        removes_last_owner,
    }
}

/// The `from` of a protection change: the stored level; an unreadable row
/// counts as Owner-level (only an Owner or an administrator removes it),
/// an absent one as none (the command then answers 404).
pub fn protection_level(state: RuleState) -> Option<Role> {
    match state {
        RuleState::New | RuleState::Absent => None,
        RuleState::Level(role) => Some(role),
        RuleState::Unreadable => Some(Role::Owner),
    }
}

/// forge-auth's loaded project from the transaction's facts.
fn loaded(facts: &projects::ProjectAccessFacts) -> LoadedProject {
    LoadedProject {
        id: facts.project,
        visibility: facts.access.visibility,
        role: facts.access.role,
        pending_deletion: facts.access.pending_deletion,
    }
}
