//! `forge admin agent-key register|retire|revoke` (plan 16 A5, ADR-0032
//! A3 and A5 amendments, runbook agent-signing-key): the operator manages
//! the agent marketplace's signing keys — never over HTTP.
//!
//! A mutating operator command and, in production, an approved runbook
//! step. It connects as `forge_maint` (`database.maint_url` /
//! `database.maint_password_file`, ADR-0018 §1) and calls
//! `forge.agent_signing_key_manage` (owned by forge_seq; forge_app cannot),
//! which writes the key's audit row (`agent_signing_key.registered` /
//! `.retired` / `.revoked`).
//!
//! `register --kid N` reads `agent.signing_keys_file` for kid N's public
//! key (the seed never leaves forge-core): register a kid **before** it is
//! the file's highest (the one that signs). `retire --kid N` stops it
//! signing (it still verifies what it signed); `revoke --kid N --reason`
//! refuses every signature it made (runbook agent-supply-chain).
//!
//! `register` is idempotent and verifies its result (the deploy runs it on
//! every deploy): it reads `forge.agent_signing_keys` with the app login
//! (forge_maint cannot read the table) and
//! - succeeds without a change when the kid is registered with the file's
//!   public key (`already registered`), also when a concurrent register
//!   inserted it first;
//! - refuses with `FG-AGENT-0014` `key_mismatch` when the kid is registered
//!   with another public key, `key_revoked` when it is revoked, and
//!   `signing_key_retired` when the file's signing kid is retired (the
//!   doctor check `agent.signing_keys` would fail on each);
//! - otherwise registers it and reads it back with the same rules.

use forge_core::config::Config;
use forge_core::RequestId;
use forge_db::agent_marketplace::{manage_signing_key, signing_keys, KeyAction, StoredSigningKey};
use forge_db::Db;
use forge_errors::{ErrorCode, ForgeError};

use crate::runtime::block_on;

/// What the operator asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyCommand {
    Register { kid: u32 },
    Retire { kid: u32 },
    Revoke { kid: u32, reason: String },
}

fn not_in_file(kid: u32) -> ForgeError {
    forge_core::agent_signing::key_file_invalid("key_not_in_file").with_context("kid", kid)
}

/// Run `command`; the line it prints.
pub fn run(
    cfg: &Config,
    command: &KeyCommand,
    request_id: &RequestId,
) -> Result<String, ForgeError> {
    let (kid, line) = match command {
        KeyCommand::Register { kid } => {
            let file = cfg
                .agent
                .signing_keys()?
                .ok_or_else(|| forge_core::agent_signing::key_file_invalid("not_configured"))?;
            let key = file
                .keys()
                .find(|k| k.kid == *kid)
                .ok_or_else(|| not_in_file(*kid))?;
            let signing = file.signing_kid() == *kid;
            return register(cfg, *kid, &key.public_key, signing, request_id);
        }
        KeyCommand::Retire { kid } | KeyCommand::Revoke { kid, .. } => (*kid, None::<String>),
    };
    if let KeyCommand::Revoke { reason, .. } = command {
        let n = reason.trim().chars().count();
        if !(1..=500).contains(&n) {
            return Err(ForgeError::new(ErrorCode::RequestInvalid)
                .with_context("param", "reason")
                .with_context("reason", "length"));
        }
    }
    let kid_text = kid.to_string();
    let action = match (command, line.as_deref()) {
        (KeyCommand::Register { .. }, Some(public_key)) => KeyAction::Register { public_key },
        (KeyCommand::Retire { .. }, _) => KeyAction::Retire,
        (KeyCommand::Revoke { reason, .. }, _) => KeyAction::Revoke {
            reason: reason.trim(),
        },
        (KeyCommand::Register { .. }, None) => {
            return Err(ForgeError::new(ErrorCode::Internal).with_context("reason", "no_public_key"))
        }
    };
    let verb = match action {
        KeyAction::Register { .. } => "registered",
        KeyAction::Retire => "retired",
        KeyAction::Revoke { .. } => "revoked",
    };
    block_on(async {
        let mut maint = Db::connect_maint(&cfg.database).await?;
        let done = manage_signing_key(&mut maint, &kid_text, action, request_id).await;
        maint.close().await;
        let row = done?;
        tracing::warn!(
            target: "forge_cli",
            event = "forge.agent.signing_key_changed",
            request_id = %request_id,
            kid,
            action = verb,
            key_row_id = row,
            "agent signing key {verb}"
        );
        Ok(format!("agent signing key {kid} {verb}\n"))
    })
}

/// Where kid `kid` stands in `forge.agent_signing_keys` against the file's
/// public key (pure: the tests feed the rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// No row for the kid.
    Missing,
    /// Registered with the file's public key and usable.
    Registered,
    /// A row that makes the doctor check fail: the reason.
    Refused(&'static str),
}

fn standing(stored: &[StoredSigningKey], kid: u32, public_key: &str, signing: bool) -> Standing {
    let kid_text = kid.to_string();
    let Some(row) = stored.iter().find(|s| s.kid == kid_text) else {
        return Standing::Missing;
    };
    if row.public_key != public_key {
        Standing::Refused("key_mismatch")
    } else if row.revoked {
        Standing::Refused("key_revoked")
    } else if signing && row.retired {
        Standing::Refused("signing_key_retired")
    } else {
        Standing::Registered
    }
}

fn refused(reason: &'static str, kid: u32) -> ForgeError {
    forge_core::agent_signing::key_file_invalid(reason)
        .with_context("kid", kid)
        .with_context("runbook", "agent-signing-key")
}

/// `register --kid N`, idempotent and verified (module docs).
fn register(
    cfg: &Config,
    kid: u32,
    public_key: &str,
    signing: bool,
    request_id: &RequestId,
) -> Result<String, ForgeError> {
    block_on(async {
        let db = Db::connect(&cfg.database).await?;
        let done = register_with(&db, cfg, kid, public_key, signing, request_id).await;
        db.close().await;
        done
    })
}

async fn register_with(
    db: &Db,
    cfg: &Config,
    kid: u32,
    public_key: &str,
    signing: bool,
    request_id: &RequestId,
) -> Result<String, ForgeError> {
    match standing(&signing_keys(db).await?, kid, public_key, signing) {
        Standing::Registered => return Ok(format!("agent signing key {kid} already registered\n")),
        Standing::Refused(reason) => return Err(refused(reason, kid)),
        Standing::Missing => {}
    }
    let kid_text = kid.to_string();
    let mut maint = Db::connect_maint(&cfg.database).await?;
    let inserted = manage_signing_key(
        &mut maint,
        &kid_text,
        KeyAction::Register { public_key },
        request_id,
    )
    .await;
    maint.close().await;
    // The insert's outcome is logged before the read-back decides.
    match &inserted {
        Ok(row) => tracing::info!(
            target: "forge_cli",
            event = "forge.agent.signing_key_inserted",
            request_id = %request_id,
            kid,
            key_row_id = *row,
            "agent signing key row inserted; verifying"
        ),
        Err(e) if is_unique_violation(e) => {}
        Err(e) => tracing::warn!(
            target: "forge_cli",
            event = "forge.agent.signing_key_changed",
            request_id = %request_id,
            kid,
            action = "registered",
            outcome = "unknown",
            error_code = e.code().id(),
            context = ?e.context(),
            "agent signing key register failed; the read-back decides"
        ),
    }
    // Read back: a concurrent register that inserted the same key first is
    // a success; any other row (or none) is refused.
    let stored = signing_keys(db).await.map_err(|e| match &inserted {
        Ok(row) => e.with_context("key_row_id", *row),
        Err(_) => e,
    })?;
    let after = standing(&stored, kid, public_key, signing);
    match (inserted, after) {
        (Ok(row), Standing::Registered) => {
            tracing::warn!(
                target: "forge_cli",
                event = "forge.agent.signing_key_changed",
                request_id = %request_id,
                kid,
                action = "registered",
                outcome = "registered",
                key_row_id = row,
                "agent signing key registered"
            );
            Ok(format!("agent signing key {kid} registered\n"))
        }
        (Err(e), Standing::Registered) if is_unique_violation(&e) => {
            // Not hidden: the insert lost to a concurrent register of the
            // same key (23505), which the read-back just verified.
            tracing::info!(
                target: "forge_cli",
                event = "forge.agent.signing_key_register_raced",
                request_id = %request_id,
                kid,
                error_code = e.code().id(),
                "agent signing key registered concurrently with the same key"
            );
            Ok(format!("agent signing key {kid} already registered\n"))
        }
        // The insert failed otherwise (logged above, outcome unknown), yet
        // the row is there with the file's key: verified, so registered.
        (Err(_), Standing::Registered) => Ok(format!(
            "agent signing key {kid} registered (verified after an insert error)\n"
        )),
        (_, Standing::Refused(reason)) => Err(refused(reason, kid)),
        (Err(e), Standing::Missing) => Err(e),
        (Ok(row), Standing::Missing) => Err(ForgeError::new(ErrorCode::Internal)
            .with_context("reason", "registered_key_missing")
            .with_context("kid", kid)
            .with_context("key_row_id", row)),
    }
}

/// A unique violation (SQLSTATE 23505): the kid or the public key has a
/// row already (forge-db keeps the state in the error's context).
fn is_unique_violation(e: &ForgeError) -> bool {
    e.code() == ErrorCode::DbQueryFailed
        && e.context()
            .iter()
            .any(|(k, v)| *k == "sqlstate" && v == "23505")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kid: &str, key: &str, retired: bool, revoked: bool) -> StoredSigningKey {
        StoredSigningKey {
            kid: kid.to_owned(),
            public_key: key.to_owned(),
            retired,
            revoked,
        }
    }

    #[test]
    fn register_is_idempotent_and_refuses_another_key() {
        let stored = [
            row("1", "AAA=", false, false),
            row("2", "BBB=", true, false),
        ];
        assert_eq!(standing(&stored, 1, "AAA=", true), Standing::Registered);
        assert_eq!(standing(&stored, 3, "CCC=", true), Standing::Missing);
        assert_eq!(
            standing(&stored, 1, "XXX=", true),
            Standing::Refused("key_mismatch")
        );
        // A retired kid is fine unless it is the one that signs.
        assert_eq!(standing(&stored, 2, "BBB=", false), Standing::Registered);
        assert_eq!(
            standing(&stored, 2, "BBB=", true),
            Standing::Refused("signing_key_retired")
        );
        let revoked = [row("1", "AAA=", false, true)];
        assert_eq!(
            standing(&revoked, 1, "AAA=", false),
            Standing::Refused("key_revoked")
        );
        let e = refused("key_mismatch", 1);
        assert_eq!(e.code(), ErrorCode::SigningKeyFileInvalid);
    }

    #[test]
    fn only_a_unique_violation_is_a_race() {
        let unique = ForgeError::new(ErrorCode::DbQueryFailed).with_context("sqlstate", "23505");
        assert!(is_unique_violation(&unique));
        let other = ForgeError::new(ErrorCode::DbQueryFailed).with_context("sqlstate", "42501");
        assert!(!is_unique_violation(&other));
        let timeout = ForgeError::new(ErrorCode::DbUnavailable).with_context("sqlstate", "23505");
        assert!(!is_unique_violation(&timeout));
    }
}
