-- Plan 16 §10.2 / §11.3 P2 (B5, ADR-0032 Amendment 2026-12-07 P2): a
-- person's own agent models ("マイモデル") — a name, and append-only
-- versions, each a fully pinned selection of published part versions.
--
-- forge.agent_models (audited on ('agent_model', id)): one model.
--   owner_user_id  the person whose model it is (only they read it; the
--                  routes answer anyone else 404, administrators included)
--   name           1..=100 characters, no control character
--   archived_at    set once (hidden from the list, no new version); the
--                  only column that ever changes
-- Never deleted (guard agent_models_forward).
--
-- forge.agent_model_versions (audited on ('agent_model', model_id)): one
-- saved version, APPEND-ONLY — never updated or deleted
-- (guard agent_model_versions_forward):
--   version      1, 2, …; (model_id, version) is unique: two saves of the
--                same next version are a compare-and-swap, the loser is
--                FG-AGENT-0023 (forge-db agent_models::save_version)
--   source       the builder's input as given (base `slug@version`, slot
--                overrides, added parts, or an explicit selection) — what
--                the builder screen reopens
--   selection    the fully pinned parts: [{slug, version, selected_by,
--                reason}] (what compile, the ZIP and apply use)
--   lock_digest  sha256 of the project-less build's agent.lock.json
-- A version is inserted only into a model that is not archived (the guard
-- locks the model row FOR SHARE, so an archive waits for the insert).

CREATE TABLE forge.agent_models (
    id             bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    owner_user_id  bigint NOT NULL REFERENCES forge.users (id),
    name           text NOT NULL CONSTRAINT agent_models_name
        CHECK (char_length(name) BETWEEN 1 AND 100 AND name !~ '[[:cntrl:]]'),
    created_at     timestamptz NOT NULL DEFAULT now(),
    archived_at    timestamptz
);
CREATE INDEX agent_models_owner ON forge.agent_models (owner_user_id, id);

CREATE TABLE forge.agent_model_versions (
    id           bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    model_id     bigint NOT NULL REFERENCES forge.agent_models (id),
    version      integer NOT NULL CONSTRAINT agent_model_versions_version
        CHECK (version BETWEEN 1 AND 100000),
    source       jsonb NOT NULL CONSTRAINT agent_model_versions_source
        CHECK (jsonb_typeof(source) = 'object' AND octet_length(source::text) <= 65536),
    selection    jsonb NOT NULL CONSTRAINT agent_model_versions_selection
        CHECK (jsonb_typeof(selection) = 'array' AND jsonb_array_length(selection) BETWEEN 1 AND 200
               AND octet_length(selection::text) <= 131072),
    lock_digest  text NOT NULL CONSTRAINT agent_model_versions_lock_digest
        CHECK (lock_digest ~ '^sha256:[0-9a-f]{64}$'),
    created_at   timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT agent_model_versions_one_version UNIQUE (model_id, version)
);

CREATE FUNCTION forge.agent_models_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'an agent model of forge.agent_models is never deleted';
    END IF;
    IF NEW.id IS DISTINCT FROM OLD.id
       OR NEW.owner_user_id IS DISTINCT FROM OLD.owner_user_id
       OR NEW.name IS DISTINCT FROM OLD.name
       OR NEW.created_at IS DISTINCT FROM OLD.created_at THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'an agent model of forge.agent_models changes only its archived_at';
    END IF;
    IF OLD.archived_at IS NOT NULL AND NEW.archived_at IS DISTINCT FROM OLD.archived_at THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'the archive of an agent model of forge.agent_models is set once';
    END IF;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION forge.agent_models_guard() FROM PUBLIC;
CREATE TRIGGER agent_models_forward BEFORE DELETE OR UPDATE ON forge.agent_models
    FOR EACH ROW EXECUTE FUNCTION forge.agent_models_guard();
ALTER TABLE forge.agent_models ENABLE ALWAYS TRIGGER agent_models_forward;

CREATE FUNCTION forge.agent_model_versions_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF TG_OP <> 'INSERT' THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'a version of forge.agent_model_versions is never changed or deleted';
    END IF;
    -- Locked: an archive waits for this insert's transaction.
    IF NOT EXISTS (SELECT 1 FROM forge.agent_models AS m
                   WHERE m.id = NEW.model_id AND m.archived_at IS NULL
                   FOR SHARE) THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'an archived agent model of forge.agent_models gets no new version';
    END IF;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION forge.agent_model_versions_guard() FROM PUBLIC;
CREATE TRIGGER agent_model_versions_forward BEFORE INSERT OR DELETE OR UPDATE
    ON forge.agent_model_versions
    FOR EACH ROW EXECUTE FUNCTION forge.agent_model_versions_guard();
ALTER TABLE forge.agent_model_versions ENABLE ALWAYS TRIGGER agent_model_versions_forward;

-- ── Audit triggers (tables.toml kind = "audited") ──

CREATE CONSTRAINT TRIGGER audited_change_present
    AFTER INSERT OR DELETE OR UPDATE OF id, owner_user_id, name, created_at, archived_at
    ON forge.agent_models
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION forge.audited_change_present('agent_model', 'id', '', '');
ALTER TABLE forge.agent_models ENABLE ALWAYS TRIGGER audited_change_present;

CREATE CONSTRAINT TRIGGER audited_change_present
    AFTER INSERT OR DELETE OR UPDATE OF id, model_id, version, source, selection, lock_digest,
        created_at
    ON forge.agent_model_versions
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION forge.audited_change_present('agent_model', 'model_id', '', '');
ALTER TABLE forge.agent_model_versions ENABLE ALWAYS TRIGGER audited_change_present;

-- ── Privileges: no DELETE; INSERT of the caller's columns; UPDATE of
-- archived_at only ──

GRANT SELECT ON forge.agent_models TO forge_app;
GRANT INSERT (owner_user_id, name) ON forge.agent_models TO forge_app;
GRANT UPDATE (archived_at) ON forge.agent_models TO forge_app;
GRANT SELECT ON forge.agent_models TO forge_ro;
GRANT SELECT ON forge.agent_model_versions TO forge_app;
GRANT INSERT (model_id, version, source, selection, lock_digest)
    ON forge.agent_model_versions TO forge_app;
GRANT SELECT ON forge.agent_model_versions TO forge_ro;

INSERT INTO forge_audit.guarded_objects (object_type, object_identity) VALUES
    ('function', 'forge.agent_models_guard()'),
    ('trigger', 'agent_models_forward on forge.agent_models'),
    ('trigger', 'audited_change_present on forge.agent_models'),
    ('function', 'forge.agent_model_versions_guard()'),
    ('trigger', 'agent_model_versions_forward on forge.agent_model_versions'),
    ('trigger', 'audited_change_present on forge.agent_model_versions')
ON CONFLICT DO NOTHING;

INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, details)
VALUES ('system', 'db.migrate', 'succeeded', 'migration', 'db.migrate',
    '{"version": 20270123100000, "guarded_changes": ["forge.agent_models_guard", "forge.agent_models.agent_models_forward", "forge.agent_models.audited_change_present", "forge.agent_model_versions_guard", "forge.agent_model_versions.agent_model_versions_forward", "forge.agent_model_versions.audited_change_present"]}');
