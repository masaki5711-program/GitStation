//! The permission matrix rows of browser part authoring (plan 16 §11.2 P1,
//! ADR-0032 Amendment 2026-12-07 P1):
//!
//! - `AgentPartAuthorCheck` on the instance: the community verdict on a
//!   draft — it writes nothing, so every signed-in account with `read_api`
//!   (a person, an agent's token, a service account, a bot).
//! - `AgentPartAuthorPublish` on a personal namespace: the namespace's
//!   owner alone, a person in a web session only — an agent's token, a
//!   personal access token, a service account and a bot are refused
//!   (403), and another person's namespace is 404 for everybody,
//!   administrators included. Acting for a person and CI credentials are
//!   the generated rows (`ActAsRule::Denied`, `CiRule::Denied`).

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

/// Every authoring row (`matrix::ROWS` appends them).
#[rustfmt::skip]
pub(crate) const AUTHORING_ROWS: &[Row] = &[
    // --- AgentPartAuthorCheck: every signed-in account, read_api ---
    row(A::AgentPartAuthorCheck, W::NonMember, F::Instance, Allow),
    row(A::AgentPartAuthorCheck, W::NonMemberTokenReadApi, F::Instance, Allow),
    row(A::AgentPartAuthorCheck, W::AgentTokenReadApi, F::Instance, Allow),
    row(A::AgentPartAuthorCheck, W::BotNonMemberTokenReadApi, F::Instance, Allow),
    row(A::AgentPartAuthorCheck, W::ServiceAccountNonMemberTokenReadApi, F::Instance, Allow),
    row(A::AgentPartAuthorCheck, W::Anonymous, F::Instance, deny(E::Unauthenticated)),
    row(A::AgentPartAuthorCheck, W::Disabled, F::Instance, deny(E::AccountDisabled)),
    row(A::AgentPartAuthorCheck, W::DevTokenUserEmail, F::Instance, deny(E::InsufficientScope)),
    row(A::AgentPartAuthorCheck, W::DevTokenReadRepository, F::Instance, deny(E::InsufficientScope)),
    // A draft is no resource of a namespace.
    row(A::AgentPartAuthorCheck, W::Developer, F::OwnNamespace, deny(E::Internal)),

    // --- AgentPartAuthorPublish: the owner's own session ---
    row(A::AgentPartAuthorPublish, W::NonMember, F::OwnNamespace, Allow),
    row(A::AgentPartAuthorPublish, W::Developer, F::OwnNamespace, Allow),
    row(A::AgentPartAuthorPublish, W::Admin, F::OwnNamespace, Allow),
    // Another person's namespace: 404, administrators included.
    row(A::AgentPartAuthorPublish, W::NonMember, F::ForeignNamespace, deny(E::NotFound)),
    row(A::AgentPartAuthorPublish, W::Owner, F::ForeignNamespace, deny(E::NotFound)),
    row(A::AgentPartAuthorPublish, W::Admin, F::ForeignNamespace, deny(E::NotFound)),
    row(A::AgentPartAuthorPublish, W::Admin, F::ServiceAccountNamespace, deny(E::NotFound)),
    // Tokens: a session only (an agent's token and a PAT alike).
    row(A::AgentPartAuthorPublish, W::AgentTokenApi, F::OwnNamespace, deny(E::InsufficientScope)),
    row(A::AgentPartAuthorPublish, W::AgentOwnerTokenApi, F::OwnNamespace, deny(E::InsufficientScope)),
    row(A::AgentPartAuthorPublish, W::DevTokenApi, F::OwnNamespace, deny(E::InsufficientScope)),
    row(A::AgentPartAuthorPublish, W::OwnerTokenApi, F::OwnNamespace, deny(E::InsufficientScope)),
    row(A::AgentPartAuthorPublish, W::AdminTokenAdmin, F::ForeignNamespace, deny(E::InsufficientScope)),
    // A service account's or a bot's session: people only.
    row(A::AgentPartAuthorPublish, W::ServiceAccountAdminSession, F::OwnNamespace, deny(E::Forbidden)),
    row(A::AgentPartAuthorPublish, W::BotAdminSession, F::OwnNamespace, deny(E::Forbidden)),
    row(A::AgentPartAuthorPublish, W::Anonymous, F::OwnNamespace, deny(E::Unauthenticated)),
    row(A::AgentPartAuthorPublish, W::Disabled, F::OwnNamespace, deny(E::AccountDisabled)),
    // The namespace is the only resource it is decided on.
    row(A::AgentPartAuthorPublish, W::Admin, F::Instance, deny(E::Internal)),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Resource;
    use crate::{authorize, AccountKind};
    use forge_core::UserId;

    fn decided(actor: W, fixture: F) -> Result<(), forge_errors::ForgeError> {
        authorize(
            &actor.principal(),
            A::AgentPartAuthorPublish,
            &fixture.resource(actor),
        )
    }

    fn code(r: Result<(), forge_errors::ForgeError>) -> E {
        r.expect_err("denied").code()
    }

    #[test]
    fn authoring_denied_for_agent_token() {
        assert_eq!(
            code(decided(W::AgentTokenApi, F::OwnNamespace)),
            E::InsufficientScope
        );
        assert_eq!(
            code(decided(W::AgentOwnerTokenApi, F::OwnNamespace)),
            E::InsufficientScope
        );
        // The check writes nothing: an agent may ask for the verdict.
        assert!(authorize(
            &W::AgentTokenReadApi.principal(),
            A::AgentPartAuthorCheck,
            &Resource::Instance
        )
        .is_ok());
    }

    #[test]
    fn authoring_denied_for_pat() {
        assert_eq!(
            code(decided(W::DevTokenApi, F::OwnNamespace)),
            E::InsufficientScope
        );
        assert_eq!(
            code(decided(W::OwnerTokenApi, F::OwnNamespace)),
            E::InsufficientScope
        );
        // The same person in a web session is allowed.
        assert!(decided(W::Developer, F::OwnNamespace).is_ok());
    }

    #[test]
    fn authoring_denied_for_other_namespace() {
        assert_eq!(
            code(decided(W::NonMember, F::ForeignNamespace)),
            E::NotFound
        );
        assert_eq!(code(decided(W::Owner, F::ForeignNamespace)), E::NotFound);
        // A bot's own namespace is no person's either.
        let bot_namespace = Resource::Namespace {
            owner: UserId::new(1),
            owner_kind: AccountKind::Bot,
        };
        assert!(authorize(
            &W::NonMember.principal(),
            A::AgentPartAuthorPublish,
            &bot_namespace
        )
        .is_err());
    }

    #[test]
    fn authoring_denied_for_admin_other_namespace() {
        assert_eq!(code(decided(W::Admin, F::ForeignNamespace)), E::NotFound);
        assert_eq!(
            code(decided(W::Admin, F::ServiceAccountNamespace)),
            E::NotFound
        );
        assert!(decided(W::Admin, F::OwnNamespace).is_ok());
    }
}
