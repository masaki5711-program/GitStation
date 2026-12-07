//! The permission matrix rows of the CLI distribution (`ClientDownload`:
//! `GET /api/v1/clients` and `GET /api/v1/clients/gstn/{target}/binary`).
//! Public since 2026-12-07 (ADR-0042 amendment): the one-line installer
//! downloads `gstn` before the PC holds any credential, and `gstn setup`
//! (the browser approval, ADR-0044) is the only sign-in step. The bytes are
//! no secret and the same for everyone (the installer checks their
//! SHA-256), so anonymous callers, disabled accounts and tokens of any
//! scope are answered alike; forge-web counts the route per client address
//! (`FG-WEB-0010`). A runner and a job are still refused by their own arm
//! (`CiRule::Denied`), and acting for a person by forge-web before the
//! route runs (the act-as headers on a public route).
//!
//! `ClientInstallerRead` (`GET /-/gstn/install.ps1`, `GET /-/gstn/install.sh`,
//! ADR-0042) is public in the same way: the script carries no secret.

use forge_errors::ErrorCode as E;

use crate::action::Action as A;
use crate::matrix::{Actor as W, Expect, Expect::Allow, Fixture as F, Row};
use crate::model::JobTokenState as J;

const fn row(actor: W, expect: Expect) -> Row {
    Row {
        action: A::ClientDownload,
        actor,
        fixture: F::Instance,
        expect,
    }
}

const fn installer(actor: W) -> Row {
    Row {
        action: A::ClientInstallerRead,
        actor,
        fixture: F::Instance,
        expect: Allow,
    }
}

const fn deny(code: E) -> Expect {
    Expect::Deny(code)
}

/// Every CLI distribution row (`matrix::ROWS` appends them).
#[rustfmt::skip]
pub(crate) const CLIENT_ROWS: &[Row] = &[
    // The binary and its list: public (ADR-0042 amendment 2026-12-07).
    row(W::Anonymous, Allow),
    row(W::Disabled, Allow),
    row(W::Developer, Allow),
    row(W::DisabledAdmin, Allow),
    row(W::Admin, Allow),
    row(W::DevTokenApi, Allow),
    row(W::OwnerTokenReadApi, Allow),
    row(W::DevTokenReadRepository, Allow),
    row(W::DevTokenWriteRepository, Allow),
    row(W::AgentTokenReadApi, Allow),
    // A runner and a job download nothing through the API.
    row(W::Runner, deny(E::Forbidden)),
    row(W::Job(J::Live), deny(E::Forbidden)),
    // The installer script: public, the same body for everyone (ADR-0042).
    installer(W::Anonymous),
    installer(W::Disabled),
    installer(W::Developer),
    installer(W::DevTokenReadRepository),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// The rows decide as `authorize()` does, and the CI credentials are
    /// refused on the instance itself (not only on a project fixture).
    #[test]
    fn client_download_rows_hold_and_ci_is_refused() {
        for r in CLIENT_ROWS {
            let principal = r.actor.principal();
            let resource = r.fixture.resource(r.actor);
            let got = match crate::authorize(&principal, r.action, &resource) {
                Ok(()) => Allow,
                Err(e) => Expect::Deny(e.code()),
            };
            assert_eq!(got, r.expect, "{r:?}");
        }
        assert!(CLIENT_ROWS
            .iter()
            .any(|r| r.actor == W::Runner && r.expect == deny(E::Forbidden)));
        assert!(CLIENT_ROWS
            .iter()
            .any(|r| matches!(r.actor, W::Job(_)) && r.expect == deny(E::Forbidden)));
    }

    /// The installer and the binary it fetches are both public (ADR-0042
    /// amendment 2026-12-07): no scope, never acting for a person, and
    /// anonymous is an allow row of each.
    #[test]
    fn installer_and_binary_are_public() {
        for action in [A::ClientInstallerRead, A::ClientDownload] {
            assert!(action.is_public(), "{action:?}");
            assert_eq!(action.required_scope(), None, "{action:?}");
            // Never acting for a person (forge-web refuses the headers first).
            assert_eq!(
                action.act_as_rule(),
                crate::action::ActAsRule::Denied,
                "{action:?}"
            );
            assert!(
                CLIENT_ROWS
                    .iter()
                    .any(|r| r.action == action && r.actor == W::Anonymous && r.expect == Allow),
                "{action:?}"
            );
        }
    }
}
