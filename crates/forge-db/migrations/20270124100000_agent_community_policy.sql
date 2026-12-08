-- Plan 16 §10.1-4 / §11.5 P4 (B7, ADR-0032 Amendment 2026-12-08 P4): the
-- instance's switch that forbids community (unreviewed) agent parts.
--
-- forge.agent_community_policy_changes (audited on
-- ('agent_community_policy', id)): APPEND-ONLY — never updated or deleted
-- (guard agent_community_policy_changes_forward). Each row is one change
-- an administrator made in a web session (`AgentCommunityPolicySet`):
--   forbidden   whether community parts are forbidden from now on
--   changed_by  the administrator
-- The newest row is the policy; no row = allowed (the default). While
-- forbidden, publishing, building, saving and applying with a community
-- part are FG-AGENT-0026 and `forge/agent-lock` fails a lock that pins
-- one. Writers serialize on an advisory lock (forge_db::agent_policy);
-- the community publication reads it under the same lock, shared.

CREATE TABLE forge.agent_community_policy_changes (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    forbidden   boolean NOT NULL,
    changed_by  bigint NOT NULL REFERENCES forge.users (id),
    created_at  timestamptz NOT NULL DEFAULT now()
);

CREATE FUNCTION forge.agent_community_policy_changes_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    RAISE EXCEPTION USING ERRCODE = 'XF001',
        MESSAGE = 'a change of forge.agent_community_policy_changes is never updated or deleted';
END
$$;
REVOKE ALL ON FUNCTION forge.agent_community_policy_changes_guard() FROM PUBLIC;
CREATE TRIGGER agent_community_policy_changes_forward BEFORE DELETE OR UPDATE
    ON forge.agent_community_policy_changes
    FOR EACH ROW EXECUTE FUNCTION forge.agent_community_policy_changes_guard();
ALTER TABLE forge.agent_community_policy_changes
    ENABLE ALWAYS TRIGGER agent_community_policy_changes_forward;

-- ── Audit trigger (tables.toml kind = "audited") ──

CREATE CONSTRAINT TRIGGER audited_change_present
    AFTER INSERT OR DELETE OR UPDATE OF id, forbidden, changed_by, created_at
    ON forge.agent_community_policy_changes
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION forge.audited_change_present('agent_community_policy', 'id', '', '');
ALTER TABLE forge.agent_community_policy_changes ENABLE ALWAYS TRIGGER audited_change_present;

-- ── Privileges: no UPDATE, no DELETE; INSERT of the caller's columns ──

GRANT SELECT ON forge.agent_community_policy_changes TO forge_app;
GRANT INSERT (forbidden, changed_by) ON forge.agent_community_policy_changes TO forge_app;
GRANT SELECT ON forge.agent_community_policy_changes TO forge_ro;

INSERT INTO forge_audit.guarded_objects (object_type, object_identity) VALUES
    ('function', 'forge.agent_community_policy_changes_guard()'),
    ('trigger', 'agent_community_policy_changes_forward on forge.agent_community_policy_changes'),
    ('trigger', 'audited_change_present on forge.agent_community_policy_changes')
ON CONFLICT DO NOTHING;

INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, details)
VALUES ('system', 'db.migrate', 'succeeded', 'migration', 'db.migrate',
    '{"version": 20270124100000, "guarded_changes": ["forge.agent_community_policy_changes_guard", "forge.agent_community_policy_changes.agent_community_policy_changes_forward", "forge.agent_community_policy_changes.audited_change_present"]}');
