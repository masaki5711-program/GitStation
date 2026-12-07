-- Plan 16 §10.1 B2 (ADR-0032 Amendment 2026-12-04, Amendment B2-B4):
-- publish tiers and the base kind on the agent marketplace's tables.
--
-- forge.agent_parts:
--   tier            'official' (two-person review, A4/A5; every row before
--                   this migration) or 'community' (published by its owner
--                   alone, Markdown only, FG-AGENT-0018). The tier is also
--                   covered by the version's signature (forge_agent::
--                   sign_part); it never changes (guard agent_parts_forward).
--   owner_user_id   the person whose namespace a community slug is in
--                   (`@<user>/<name>`); NULL for an official part. Never
--                   changes.
--   slug            official: a plain slug as before; community: always
--                   `@<user>/<name>` (both plain slugs). Never the other
--                   way round (forge_agent::check_tier).
--   kind            adds 'base' (plan 16 §10.2).
--
-- forge.agent_part_versions:
--   ci_pipeline_id  stays required for an official part (the pipeline
--                   that succeeded on the tag's commit, A5); a community
--                   version has none (unreviewed, its own project's CI is
--                   not a gate) and is NULL. Checked by the insert guard.
--   capabilities    a community version declares none (checked by the
--                   insert guard, as forge_agent::check_tier).
--
-- Append-only: the earlier migrations are not edited; the guards are
-- replaced with versions that also cover the new columns.

ALTER TABLE forge.agent_parts
    ADD COLUMN tier text NOT NULL DEFAULT 'official' CONSTRAINT agent_parts_tier
        CHECK (tier IN ('official', 'community')),
    ADD COLUMN owner_user_id bigint REFERENCES forge.users (id);

ALTER TABLE forge.agent_parts
    ADD CONSTRAINT agent_parts_owner CHECK ((tier = 'community') = (owner_user_id IS NOT NULL));

ALTER TABLE forge.agent_parts DROP CONSTRAINT agent_parts_slug;
ALTER TABLE forge.agent_parts ADD CONSTRAINT agent_parts_slug CHECK (
    CASE tier
        WHEN 'official' THEN slug ~ '^[a-z0-9]([a-z0-9-]{0,62}[a-z0-9])?$'
        ELSE slug ~ '^@[a-z0-9]([a-z0-9-]{0,62}[a-z0-9])?/[a-z0-9]([a-z0-9-]{0,62}[a-z0-9])?$'
    END);

ALTER TABLE forge.agent_parts DROP CONSTRAINT agent_parts_kind;
ALTER TABLE forge.agent_parts ADD CONSTRAINT agent_parts_kind
    CHECK (kind IN ('skill', 'agent', 'rule', 'hook', 'command', 'mcp', 'adapter', 'base'));

CREATE INDEX agent_parts_owner_user ON forge.agent_parts (owner_user_id);

ALTER TABLE forge.agent_part_versions ALTER COLUMN ci_pipeline_id DROP NOT NULL;

CREATE OR REPLACE FUNCTION forge.agent_parts_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    namespace text;
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'a part of forge.agent_parts is never deleted';
    END IF;
    -- A community part (defence in depth behind forge-marketplace): its
    -- kind is a Markdown one, its namespace is not reserved and is its
    -- owner's username when it is written (a later rename keeps the slug).
    IF TG_OP = 'INSERT' THEN
        -- (A shape the CHECK constraints refuse is left to them.)
        IF NEW.tier = 'community' AND NEW.owner_user_id IS NOT NULL
           AND left(NEW.slug, 1) = '@' THEN
            IF NEW.kind NOT IN ('skill', 'agent', 'rule', 'command', 'base') THEN
                RAISE EXCEPTION USING ERRCODE = 'XF001',
                    MESSAGE = 'a community part of forge.agent_parts is Markdown only';
            END IF;
            namespace := split_part(substr(NEW.slug, 2), '/', 1);
            IF namespace IN ('forge', 'admin', 'official', 'gitstation', 'system') THEN
                RAISE EXCEPTION USING ERRCODE = 'XF001',
                    MESSAGE = 'a community namespace of forge.agent_parts is reserved';
            END IF;
            IF NOT EXISTS (SELECT 1 FROM forge.users AS u
                           WHERE u.id = NEW.owner_user_id AND u.username = namespace) THEN
                RAISE EXCEPTION USING ERRCODE = 'XF001',
                    MESSAGE = 'a community namespace of forge.agent_parts is its owner''s username';
            END IF;
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.id IS DISTINCT FROM OLD.id
       OR NEW.slug IS DISTINCT FROM OLD.slug
       OR NEW.kind IS DISTINCT FROM OLD.kind
       OR NEW.source_project_id IS DISTINCT FROM OLD.source_project_id
       OR NEW.created_by IS DISTINCT FROM OLD.created_by
       OR NEW.created_at IS DISTINCT FROM OLD.created_at
       OR NEW.tier IS DISTINCT FROM OLD.tier
       OR NEW.owner_user_id IS DISTINCT FROM OLD.owner_user_id THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'the identity of a part on forge.agent_parts never changes';
    END IF;
    IF OLD.deprecated_at IS NOT NULL AND (NEW.deprecated_at IS DISTINCT FROM OLD.deprecated_at
           OR NEW.deprecated_by IS DISTINCT FROM OLD.deprecated_by) THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'the deprecation of a part on forge.agent_parts is set once';
    END IF;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION forge.agent_parts_guard() FROM PUBLIC;
-- The guard now also sees inserts (the community checks above).
DROP TRIGGER agent_parts_forward ON forge.agent_parts;
CREATE TRIGGER agent_parts_forward BEFORE INSERT OR DELETE OR UPDATE ON forge.agent_parts
    FOR EACH ROW EXECUTE FUNCTION forge.agent_parts_guard();
ALTER TABLE forge.agent_parts ENABLE ALWAYS TRIGGER agent_parts_forward;

CREATE OR REPLACE FUNCTION forge.agent_part_versions_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    part_tier text;
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'a version of forge.agent_part_versions is never deleted';
    END IF;
    IF TG_OP = 'INSERT' THEN
        NEW.txid := pg_catalog.pg_current_xact_id();
        IF NEW.channel <> 'beta' OR NEW.state <> 'published' THEN
            RAISE EXCEPTION USING ERRCODE = 'XF001',
                MESSAGE = 'a version of forge.agent_part_versions is published to beta first';
        END IF;
        -- The key's row is not locked: forge_app may not lock it (no
        -- UPDATE privilege). A retirement or revocation racing this insert
        -- fails closed later: a retired key still verifies what it signed,
        -- a revoked key's signatures are refused (FG-AGENT-0002).
        IF NOT EXISTS (SELECT 1 FROM forge.agent_signing_keys AS k
                       WHERE k.kid = NEW.key_id AND k.retired_at IS NULL
                         AND k.revoked_at IS NULL) THEN
            RAISE EXCEPTION USING ERRCODE = 'XF001',
                MESSAGE = 'a version of forge.agent_part_versions is signed by a current key';
        END IF;
        -- Locked: a deprecation waits for this insert's transaction.
        SELECT p.tier INTO part_tier FROM forge.agent_parts AS p
            WHERE p.id = NEW.part_id AND p.deprecated_at IS NULL
            FOR SHARE;
        IF part_tier IS NULL THEN
            RAISE EXCEPTION USING ERRCODE = 'XF001',
                MESSAGE = 'a deprecated part of forge.agent_parts gets no new version';
        END IF;
        -- Plan 16 B2: an official version names the pipeline that passed;
        -- a community version names none and declares no capability.
        IF part_tier = 'official' AND NEW.ci_pipeline_id IS NULL THEN
            RAISE EXCEPTION USING ERRCODE = 'XF001',
                MESSAGE = 'an official version of forge.agent_part_versions names its pipeline';
        END IF;
        IF part_tier = 'community'
           AND (NEW.ci_pipeline_id IS NOT NULL OR cardinality(NEW.capabilities) <> 0) THEN
            RAISE EXCEPTION USING ERRCODE = 'XF001',
                MESSAGE = 'a community version of forge.agent_part_versions has no pipeline and no capability';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.id IS DISTINCT FROM OLD.id
       OR NEW.part_id IS DISTINCT FROM OLD.part_id
       OR NEW.version IS DISTINCT FROM OLD.version
       OR NEW.source_sha IS DISTINCT FROM OLD.source_sha
       OR NEW.tag IS DISTINCT FROM OLD.tag
       OR NEW.manifest IS DISTINCT FROM OLD.manifest
       OR NEW.digest IS DISTINCT FROM OLD.digest
       OR NEW.signature IS DISTINCT FROM OLD.signature
       OR NEW.key_id IS DISTINCT FROM OLD.key_id
       OR NEW.capabilities IS DISTINCT FROM OLD.capabilities
       OR NEW.published_by IS DISTINCT FROM OLD.published_by
       OR NEW.ci_pipeline_id IS DISTINCT FROM OLD.ci_pipeline_id
       OR NEW.created_at IS DISTINCT FROM OLD.created_at
       OR NEW.txid IS DISTINCT FROM OLD.txid THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'a published version of forge.agent_part_versions never changes';
    END IF;
    IF OLD.state = 'revoked' AND NEW IS DISTINCT FROM OLD THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'a revoked version of forge.agent_part_versions never changes';
    END IF;
    IF NEW.channel IS DISTINCT FROM OLD.channel
       AND NOT (OLD.channel = 'beta' AND NEW.channel = 'stable' AND NEW.state = 'published') THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'a version of forge.agent_part_versions only moves from beta to stable';
    END IF;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION forge.agent_part_versions_guard() FROM PUBLIC;

GRANT INSERT (tier, owner_user_id) ON forge.agent_parts TO forge_app;

-- The audit trigger covers the new columns (doctor: guard=audited_trigger).
DROP TRIGGER audited_change_present ON forge.agent_parts;
CREATE CONSTRAINT TRIGGER audited_change_present
    AFTER INSERT OR DELETE OR UPDATE OF id, slug, kind, source_project_id, created_by, created_at,
        deprecated_at, deprecated_by, tier, owner_user_id
    ON forge.agent_parts
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION forge.audited_change_present('agent_part', 'id', '', '');
ALTER TABLE forge.agent_parts ENABLE ALWAYS TRIGGER audited_change_present;

INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, details)
VALUES ('system', 'db.migrate', 'succeeded', 'migration', 'db.migrate',
    '{"version": 20270122100000, "guarded_changes": ["forge.agent_parts_guard", "forge.agent_parts.agent_parts_forward", "forge.agent_part_versions_guard", "forge.agent_parts.audited_change_present", "forge.agent_parts.agent_parts_tier", "forge.agent_parts.agent_parts_owner", "forge.agent_parts.agent_parts_slug", "forge.agent_parts.agent_parts_kind"]}');
