-- ADR-0021 amendment 2026-12-02: pre-provisioning the people the PFS
-- portal's user management grants GitStation (the worker task
-- `directory_sync`, `auth.directory.enabled`).
--
-- forge.directory_sync_state (DERIVED / operational, tables.toml kind =
-- "derived"): one row, the last run of the task. Nothing reads it for an
-- authorization decision; `forge doctor` (line auth.directory) and the
-- runbook read it.
--
--   last_attempt_at   when the last run ended (success or failure)
--   last_success_at   when the last run read every page and applied it
--   failures          failed runs in a row (0 after a success)
--   last_error_code   the FG code of the last failure (NULL after a success)
--   last_reason       its short reason
--   members           people listed by the last successful run
--   created_users     users it created
--   linked_users      existing users it linked by the employee number
--   renamed_users     display names it updated
--   skipped           listed people it could not link or create (FG-AUTH-0014)
--   not_enabled       listed people with enabled = false (never touched)
--
-- The users and identities themselves are written by audited changes
-- (user.created, user.identity_linked via=directory,
-- user.display_name_synced); this row holds counts only, never a name.

CREATE TABLE forge.directory_sync_state (
    id               boolean PRIMARY KEY DEFAULT true CONSTRAINT directory_sync_state_one CHECK (id),
    last_attempt_at  timestamptz NOT NULL,
    last_success_at  timestamptz,
    failures         integer NOT NULL DEFAULT 0
        CONSTRAINT directory_sync_state_failures CHECK (failures >= 0),
    last_error_code  text CONSTRAINT directory_sync_state_error_code
        CHECK (last_error_code ~ '^FG-[A-Z]{2,8}-[0-9]{4}$'),
    last_reason      text CONSTRAINT directory_sync_state_reason
        CHECK (last_reason ~ '^[a-z][a-z0-9_]{0,39}$'),
    members          integer NOT NULL DEFAULT 0
        CONSTRAINT directory_sync_state_members CHECK (members >= 0),
    created_users    integer NOT NULL DEFAULT 0
        CONSTRAINT directory_sync_state_created CHECK (created_users >= 0),
    linked_users     integer NOT NULL DEFAULT 0
        CONSTRAINT directory_sync_state_linked CHECK (linked_users >= 0),
    renamed_users    integer NOT NULL DEFAULT 0
        CONSTRAINT directory_sync_state_renamed CHECK (renamed_users >= 0),
    skipped          integer NOT NULL DEFAULT 0
        CONSTRAINT directory_sync_state_skipped CHECK (skipped >= 0),
    not_enabled      integer NOT NULL DEFAULT 0
        CONSTRAINT directory_sync_state_not_enabled CHECK (not_enabled >= 0),
    CONSTRAINT directory_sync_state_failure_shape
        CHECK ((failures = 0) = (last_error_code IS NULL))
);

GRANT SELECT, INSERT, UPDATE ON forge.directory_sync_state TO forge_app;
GRANT SELECT ON forge.directory_sync_state TO forge_ro;

INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, details)
VALUES ('system', 'db.migrate', 'succeeded', 'migration', 'db.migrate',
    '{"version": 20270119143000, "guarded_changes": []}');
