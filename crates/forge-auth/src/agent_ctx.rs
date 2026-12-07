//! The context of the marketplace's publishing routes (plan 16 A5,
//! ADR-0032 Amendment A5): one part version as the route loaded it — what
//! it is (slug, version, the parts project, the pinned commit and tag
//! object) and the facts `authorize()` decides on ([`AgentPartView`]).
//! Sealed like every [`ResourceCtx`]: one constructor, so the target the
//! proof carries and the facts it was decided on come from one load.

use forge_core::{ProjectId, UserId};

use crate::model::{AccountKind, AgentPartView, AgentResource, CommunityPartView, Resource};
use crate::prove::{sealed, ResourceCtx};

/// What a publishing route acts on: one version of one part, pinned to the
/// commit (and tag object) the route loaded. Publishing freezes exactly
/// this commit, whatever the tag names afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPartTarget {
    pub slug: String,
    pub version: String,
    /// The parts project the tag is in (the part's `source_project_id`).
    pub source_project: ProjectId,
    /// The commit the tag peeled to when the route loaded it.
    pub source_sha: String,
    /// The object the tag named (an annotated tag: the tag object).
    pub tag_object: String,
}

/// A part version for `AgentPartPublish`, `AgentPartPromote` or
/// `AgentPartRevoke`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPartCtx {
    target: AgentPartTarget,
    view: AgentPartView,
}

impl AgentPartCtx {
    pub fn new(target: AgentPartTarget, view: AgentPartView) -> Self {
        Self { target, view }
    }

    /// The facts `authorize()` decided on.
    pub fn view(&self) -> &AgentPartView {
        &self.view
    }

    /// The target (also the proof's id).
    pub fn target(&self) -> &AgentPartTarget {
        &self.target
    }
}

impl sealed::Sealed for AgentPartCtx {}

impl ResourceCtx for AgentPartCtx {
    type Id = AgentPartTarget;
    fn resource(&self) -> Resource {
        // clone: authorize() decides on its own copy of the facts
        Resource::Agent(AgentResource::Part(self.view.clone()))
    }
    fn id(&self) -> AgentPartTarget {
        self.target.clone() // clone: the proof carries its own target
    }
}

/// A community part version for `AgentPartPublishCommunity` or
/// `AgentPartRevokeCommunity` (plan 16 §10.1, B3): the target (the source
/// project is the owner's project the tag is in) and the facts
/// `authorize()` decides on. Sealed like [`AgentPartCtx`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommunityPartCtx {
    target: AgentPartTarget,
    view: CommunityPartView,
}

impl CommunityPartCtx {
    pub fn new(target: AgentPartTarget, view: CommunityPartView) -> Self {
        Self { target, view }
    }

    /// The facts `authorize()` decided on.
    pub fn view(&self) -> &CommunityPartView {
        &self.view
    }

    /// The target (also the proof's id).
    pub fn target(&self) -> &AgentPartTarget {
        &self.target
    }
}

impl sealed::Sealed for CommunityPartCtx {}

impl ResourceCtx for CommunityPartCtx {
    type Id = AgentPartTarget;
    fn resource(&self) -> Resource {
        // clone: authorize() decides on its own copy of the facts
        Resource::Agent(AgentResource::CommunityPart(self.view.clone()))
    }
    fn id(&self) -> AgentPartTarget {
        self.target.clone() // clone: the proof carries its own target
    }
}

/// One agent model of a person (plan 16 §11.3 P2: `AgentModelRead`,
/// `…Export`, `…Save`, `…Archive`), as the route loaded it: decided on its
/// owner's namespace (another person's is 404, administrators included).
/// The proof's id is the model's id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentModelCtx {
    model: i64,
    owner: UserId,
}

impl AgentModelCtx {
    pub fn new(model: i64, owner: UserId) -> Self {
        Self { model, owner }
    }

    /// The model's owner (the person it was decided on).
    pub fn owner(&self) -> UserId {
        self.owner
    }
}

impl sealed::Sealed for AgentModelCtx {}

impl ResourceCtx for AgentModelCtx {
    type Id = i64;
    fn resource(&self) -> Resource {
        // A model is only ever a person's (`forge.agent_models.owner_user_id`
        // is written from a person's session).
        Resource::Namespace {
            owner: self.owner,
            owner_kind: AccountKind::Human,
        }
    }
    fn id(&self) -> i64 {
        self.model
    }
}

#[cfg(test)]
mod tests {
    use forge_core::{GroupSight, UserId};

    use super::*;
    use crate::model::Role;

    /// The context hands authorize() exactly the loaded facts and the
    /// proof exactly the loaded target.
    #[test]
    fn the_context_carries_the_loaded_facts() {
        let view = AgentPartView {
            group_role: Some(Role::Maintainer),
            group_sight: GroupSight::ROLE_ONLY,
            tag_pusher: Some(UserId::new(2)),
            tag_authors: vec![UserId::new(3)],
            network: true,
        };
        let target = AgentPartTarget {
            slug: "guard-hook".to_owned(),
            version: "1.0.0".to_owned(),
            source_project: ProjectId::new(7),
            source_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            tag_object: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        };
        let ctx = AgentPartCtx::new(target.clone(), view.clone());
        assert_eq!(
            ctx.resource(),
            Resource::Agent(AgentResource::Part(view.clone()))
        );
        assert_eq!(ctx.id(), target);
        assert_eq!(ctx.view(), &view);
    }
}
