//! The permission matrix rows of the builder without a project and a
//! person's agent models (plan 16 §10.2, §11.3 P2, ADR-0032 Amendment
//! 2026-12-07 P2):
//!
//! - `AgentBuilderPreview` on the instance: the Dry-Run and the ZIP of a
//!   base and its slot choices — it writes nothing, so every signed-in
//!   account with `read_api`.
//! - `AgentModelList` on the instance: the caller's own models (the route
//!   reads only the caller's rows), every signed-in account, `read_api`.
//! - `AgentModelRead` / `AgentModelExport` on the model (its owner's
//!   namespace, `AgentModelCtx`): the owner only, a PAT or an agent's token
//!   of theirs included (`gstn agent install --model`); another person's
//!   model is 404 for everybody, administrators included.
//! - `AgentModelSave` (on the instance: a new model; on the model: the
//!   next version) and `AgentModelArchive`: the owner, a person in a web
//!   session only — an agent's token, a PAT, a service account and a bot
//!   are refused (403); another person's model 404.
//! - `AgentModelApply` on the project: the builder's merge request
//!   (`AgentBuilderCompile`'s rule: a Developer, a person); the route
//!   proves `AgentModelRead` on the model as well.
//!
//! Acting for a person and CI credentials are the generated rows
//! (`ActAsRule::Denied`, `CiRule::Denied`).

use forge_errors::ErrorCode as E;

use crate::action::Action as A;
use crate::matrix::{Actor as W, Expect, Expect::Allow, Fixture as F, Row};

const fn row(action: A, actor: W, fixture: F, expect: Expect) -> Row {
    Row {
        action,
        actor,
        fixture,
        expect,
    }
}

const fn deny(code: E) -> Expect {
    Expect::Deny(code)
}

/// Every row (`matrix::ROWS` appends them).
#[rustfmt::skip]
pub(crate) const AGENT_MODEL_ROWS: &[Row] = &[
    // --- AgentBuilderPreview: every signed-in account, read_api ---
    row(A::AgentBuilderPreview, W::NonMember, F::Instance, Allow),
    row(A::AgentBuilderPreview, W::NonMemberTokenReadApi, F::Instance, Allow),
    row(A::AgentBuilderPreview, W::AgentTokenReadApi, F::Instance, Allow),
    row(A::AgentBuilderPreview, W::BotNonMemberTokenReadApi, F::Instance, Allow),
    row(A::AgentBuilderPreview, W::ServiceAccountNonMemberTokenReadApi, F::Instance, Allow),
    row(A::AgentBuilderPreview, W::Anonymous, F::Instance, deny(E::Unauthenticated)),
    row(A::AgentBuilderPreview, W::Disabled, F::Instance, deny(E::AccountDisabled)),
    row(A::AgentBuilderPreview, W::DevTokenUserEmail, F::Instance, deny(E::InsufficientScope)),
    row(A::AgentBuilderPreview, W::DevTokenReadRepository, F::Instance, deny(E::InsufficientScope)),
    // A preview is no resource of a project.
    row(A::AgentBuilderPreview, W::Developer, F::PrivateProject, deny(E::Internal)),

    // --- AgentModelList: the caller's own, read_api ---
    row(A::AgentModelList, W::NonMember, F::Instance, Allow),
    row(A::AgentModelList, W::NonMemberTokenReadApi, F::Instance, Allow),
    row(A::AgentModelList, W::AgentTokenReadApi, F::Instance, Allow),
    row(A::AgentModelList, W::Anonymous, F::Instance, deny(E::Unauthenticated)),
    row(A::AgentModelList, W::Disabled, F::Instance, deny(E::AccountDisabled)),
    row(A::AgentModelList, W::DevTokenUserEmail, F::Instance, deny(E::InsufficientScope)),
    row(A::AgentModelList, W::Developer, F::ForeignNamespace, deny(E::Internal)),

    // --- AgentModelRead / AgentModelExport: the owner only ---
    row(A::AgentModelRead, W::NonMember, F::OwnNamespace, Allow),
    row(A::AgentModelRead, W::NonMemberTokenReadApi, F::OwnNamespace, Allow),
    row(A::AgentModelRead, W::AgentTokenReadApi, F::OwnNamespace, Allow),
    row(A::AgentModelRead, W::Admin, F::OwnNamespace, Allow),
    row(A::AgentModelRead, W::NonMember, F::ForeignNamespace, deny(E::NotFound)),
    row(A::AgentModelRead, W::Admin, F::ForeignNamespace, deny(E::NotFound)),
    row(A::AgentModelRead, W::AdminTokenReadApiAdmin, F::ForeignNamespace, deny(E::NotFound)),
    row(A::AgentModelRead, W::Anonymous, F::OwnNamespace, deny(E::Unauthenticated)),
    row(A::AgentModelRead, W::Disabled, F::OwnNamespace, deny(E::AccountDisabled)),
    row(A::AgentModelRead, W::DevTokenUserEmail, F::OwnNamespace, deny(E::InsufficientScope)),
    row(A::AgentModelExport, W::NonMember, F::OwnNamespace, Allow),
    row(A::AgentModelExport, W::NonMemberTokenReadApi, F::OwnNamespace, Allow),
    row(A::AgentModelExport, W::AgentTokenReadApi, F::OwnNamespace, Allow),
    row(A::AgentModelExport, W::Owner, F::ForeignNamespace, deny(E::NotFound)),
    row(A::AgentModelExport, W::Admin, F::ForeignNamespace, deny(E::NotFound)),
    row(A::AgentModelExport, W::Anonymous, F::OwnNamespace, deny(E::Unauthenticated)),
    row(A::AgentModelExport, W::DevTokenReadRepository, F::OwnNamespace, deny(E::InsufficientScope)),
    row(A::AgentModelExport, W::Admin, F::PrivateProject, deny(E::Internal)),

    // --- AgentModelSave: the owner's own session ---
    row(A::AgentModelSave, W::NonMember, F::Instance, Allow),
    row(A::AgentModelSave, W::NonMember, F::OwnNamespace, Allow),
    row(A::AgentModelSave, W::Admin, F::OwnNamespace, Allow),
    row(A::AgentModelSave, W::NonMember, F::ForeignNamespace, deny(E::NotFound)),
    row(A::AgentModelSave, W::Admin, F::ForeignNamespace, deny(E::NotFound)),
    // Tokens: a session only (an agent's token and a PAT alike).
    row(A::AgentModelSave, W::AgentTokenApi, F::OwnNamespace, deny(E::InsufficientScope)),
    row(A::AgentModelSave, W::AgentOwnerTokenApi, F::Instance, deny(E::InsufficientScope)),
    row(A::AgentModelSave, W::DevTokenApi, F::OwnNamespace, deny(E::InsufficientScope)),
    row(A::AgentModelSave, W::OwnerTokenApi, F::Instance, deny(E::InsufficientScope)),
    // A service account's or a bot's session: people only.
    row(A::AgentModelSave, W::ServiceAccountAdminSession, F::OwnNamespace, deny(E::Forbidden)),
    row(A::AgentModelSave, W::BotAdminSession, F::OwnNamespace, deny(E::Forbidden)),
    row(A::AgentModelSave, W::ServiceAccountAdminSession, F::Instance, deny(E::Forbidden)),
    row(A::AgentModelSave, W::BotAdminSession, F::Instance, deny(E::Forbidden)),
    row(A::AgentModelSave, W::Anonymous, F::Instance, deny(E::Unauthenticated)),
    row(A::AgentModelSave, W::Disabled, F::OwnNamespace, deny(E::AccountDisabled)),

    // --- AgentModelArchive: as AgentModelSave, on the model ---
    row(A::AgentModelArchive, W::NonMember, F::OwnNamespace, Allow),
    row(A::AgentModelArchive, W::Admin, F::OwnNamespace, Allow),
    row(A::AgentModelArchive, W::Owner, F::ForeignNamespace, deny(E::NotFound)),
    row(A::AgentModelArchive, W::Admin, F::ForeignNamespace, deny(E::NotFound)),
    row(A::AgentModelArchive, W::DevTokenApi, F::OwnNamespace, deny(E::InsufficientScope)),
    row(A::AgentModelArchive, W::AgentTokenApi, F::OwnNamespace, deny(E::InsufficientScope)),
    row(A::AgentModelArchive, W::ServiceAccountAdminSession, F::OwnNamespace, deny(E::Forbidden)),
    row(A::AgentModelArchive, W::BotAdminSession, F::OwnNamespace, deny(E::Forbidden)),
    row(A::AgentModelArchive, W::Anonymous, F::OwnNamespace, deny(E::Unauthenticated)),
    row(A::AgentModelArchive, W::Admin, F::Instance, deny(E::Internal)),

    // --- AgentModelApply: the builder's merge request in the project ---
    row(A::AgentModelApply, W::Developer, F::PrivateProject, Allow),
    row(A::AgentModelApply, W::DevTokenApi, F::PrivateProject, Allow),
    row(A::AgentModelApply, W::Admin, F::PrivateProject, Allow),
    row(A::AgentModelApply, W::AgentTokenApi, F::PrivateProject, deny(E::Forbidden)),
    row(A::AgentModelApply, W::AgentOwnerTokenApi, F::PrivateProject, deny(E::Forbidden)),
    row(A::AgentModelApply, W::ServiceAccountTokenApi, F::PrivateProject, deny(E::Forbidden)),
    row(A::AgentModelApply, W::BotTokenApi, F::PrivateProject, deny(E::Forbidden)),
    row(A::AgentModelApply, W::Reporter, F::PrivateProject, deny(E::Forbidden)),
    row(A::AgentModelApply, W::MaintainerTokenReadApi, F::PrivateProject, deny(E::InsufficientScope)),
    row(A::AgentModelApply, W::NonMember, F::PrivateProject, deny(E::NotFound)),
    row(A::AgentModelApply, W::Developer, F::DeletedProject, deny(E::PendingDeletion)),
    row(A::AgentModelApply, W::Anonymous, F::PrivateProject, deny(E::Unauthenticated)),

    // --- AgentCommunityPolicyRead (plan 16 §11.5 P4): every signed-in
    // account, read_api ---
    row(A::AgentCommunityPolicyRead, W::NonMember, F::Instance, Allow),
    row(A::AgentCommunityPolicyRead, W::NonMemberTokenReadApi, F::Instance, Allow),
    row(A::AgentCommunityPolicyRead, W::AgentTokenReadApi, F::Instance, Allow),
    row(A::AgentCommunityPolicyRead, W::Admin, F::Instance, Allow),
    row(A::AgentCommunityPolicyRead, W::BotNonMemberTokenReadApi, F::Instance, Allow),
    row(A::AgentCommunityPolicyRead, W::ServiceAccountNonMemberTokenReadApi, F::Instance, Allow),
    row(A::AgentCommunityPolicyRead, W::Anonymous, F::Instance, deny(E::Unauthenticated)),
    row(A::AgentCommunityPolicyRead, W::Disabled, F::Instance, deny(E::AccountDisabled)),
    row(A::AgentCommunityPolicyRead, W::DevTokenUserEmail, F::Instance, deny(E::InsufficientScope)),
    row(A::AgentCommunityPolicyRead, W::DevTokenReadRepository, F::Instance, deny(E::InsufficientScope)),
    row(A::AgentCommunityPolicyRead, W::Developer, F::PrivateProject, deny(E::Internal)),

    // --- AgentCommunityPolicySet: an administrator, a person, in a web
    // session only ---
    row(A::AgentCommunityPolicySet, W::Admin, F::Instance, Allow),
    // Tokens: a session only (an administrator's PAT and agent token alike).
    row(A::AgentCommunityPolicySet, W::AdminTokenAdmin, F::Instance, deny(E::InsufficientScope)),
    row(A::AgentCommunityPolicySet, W::AgentAdminTokenAdmin, F::Instance, deny(E::InsufficientScope)),
    // A service account's or a bot's session: people only.
    row(A::AgentCommunityPolicySet, W::ServiceAccountAdminSession, F::Instance, deny(E::Forbidden)),
    row(A::AgentCommunityPolicySet, W::BotAdminSession, F::Instance, deny(E::Forbidden)),
    // Not an administrator.
    row(A::AgentCommunityPolicySet, W::Owner, F::Instance, deny(E::Forbidden)),
    row(A::AgentCommunityPolicySet, W::Maintainer, F::Instance, deny(E::Forbidden)),
    row(A::AgentCommunityPolicySet, W::NonMember, F::Instance, deny(E::Forbidden)),
    row(A::AgentCommunityPolicySet, W::AutoMerge, F::Instance, deny(E::Forbidden)),
    row(A::AgentCommunityPolicySet, W::Anonymous, F::Instance, deny(E::Unauthenticated)),
    // A CI job token (closed by default: Action::ci_rule).
    row(A::AgentCommunityPolicySet, W::Job(crate::model::JobTokenState::Live), F::Instance, deny(E::Forbidden)),
    row(A::AgentCommunityPolicyRead, W::Job(crate::model::JobTokenState::Live), F::Instance, deny(E::Forbidden)),
    row(A::AgentCommunityPolicySet, W::DisabledAdmin, F::Instance, deny(E::AccountDisabled)),
    row(A::AgentCommunityPolicySet, W::Admin, F::PrivateProject, deny(E::Internal)),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authorize;

    fn decided(action: A, actor: W, fixture: F) -> Result<(), forge_errors::ForgeError> {
        authorize(&actor.principal(), action, &fixture.resource(actor))
    }

    fn code(r: Result<(), forge_errors::ForgeError>) -> E {
        r.expect_err("denied").code()
    }

    #[test]
    fn another_persons_model_is_not_found_for_everybody() {
        for action in [
            A::AgentModelRead,
            A::AgentModelExport,
            A::AgentModelSave,
            A::AgentModelArchive,
        ] {
            for actor in [W::NonMember, W::Owner, W::Admin] {
                assert_eq!(
                    code(decided(action, actor, F::ForeignNamespace)),
                    E::NotFound,
                    "{action:?} {actor:?}"
                );
            }
            assert!(decided(action, W::NonMember, F::OwnNamespace).is_ok());
        }
    }

    #[test]
    fn saving_a_model_is_a_persons_session_only() {
        for actor in [W::DevTokenApi, W::AgentTokenApi, W::OwnerTokenApi] {
            assert_eq!(
                code(decided(A::AgentModelSave, actor, F::OwnNamespace)),
                E::InsufficientScope,
                "{actor:?}"
            );
            assert_eq!(
                code(decided(A::AgentModelArchive, actor, F::OwnNamespace)),
                E::InsufficientScope,
                "{actor:?}"
            );
        }
        // Reading and downloading one's own model with a token is fine
        // (`gstn agent install --model`).
        assert!(decided(
            A::AgentModelExport,
            W::NonMemberTokenReadApi,
            F::OwnNamespace
        )
        .is_ok());
        assert!(decided(A::AgentModelRead, W::AgentTokenReadApi, F::OwnNamespace).is_ok());
    }

    /// Plan 16 §11.5 P4: only an administrator's own web session sets the
    /// policy; an agent, a token, a service account or a bot never does.
    #[test]
    fn the_community_policy_is_an_administrators_session_only() {
        assert!(decided(A::AgentCommunityPolicySet, W::Admin, F::Instance).is_ok());
        for (actor, want) in [
            (W::AdminTokenAdmin, E::InsufficientScope),
            (W::AgentAdminTokenAdmin, E::InsufficientScope),
            (W::ServiceAccountAdminSession, E::Forbidden),
            (W::BotAdminSession, E::Forbidden),
            (W::Owner, E::Forbidden),
            (W::NonMember, E::Forbidden),
        ] {
            assert_eq!(
                code(decided(A::AgentCommunityPolicySet, actor, F::Instance)),
                want,
                "{actor:?}"
            );
        }
        assert!(decided(
            A::AgentCommunityPolicyRead,
            W::AgentTokenReadApi,
            F::Instance
        )
        .is_ok());
    }

    #[test]
    fn applying_a_model_is_the_builders_merge_request() {
        for (actor, fixture) in [
            (W::Developer, F::PrivateProject),
            (W::AgentTokenApi, F::PrivateProject),
            (W::Reporter, F::PrivateProject),
            (W::NonMember, F::PrivateProject),
        ] {
            assert_eq!(
                decided(A::AgentModelApply, actor, fixture).map_err(|e| e.code()),
                decided(A::AgentBuilderCompile, actor, fixture).map_err(|e| e.code()),
                "{actor:?}"
            );
        }
    }
}
