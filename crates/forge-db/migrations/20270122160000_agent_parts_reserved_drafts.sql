-- Plan 16 §11.2 P1 (ADR-0032 Amendment 2026-12-07 P1, review of 091ddffc):
-- `drafts` is a reserved community namespace. The browser authoring's
-- check route is `/api/v1/community-parts/drafts/check`, beside the
-- `/api/v1/community-parts/{user}/{name}/…` routes, so no person's parts
-- may live under `@drafts/…` (forge-marketplace refuses it too:
-- `community::RESERVED_NAMESPACES`, FG-AGENT-0001
-- `community_namespace_reserved`).
--
-- Append-only: 20270122100000_agent_part_tiers is not edited; the insert
-- guard is replaced with the same function plus `drafts` in the reserved
-- list (the trigger `agent_parts_forward` keeps calling it by name).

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
            IF namespace IN ('forge', 'admin', 'official', 'gitstation', 'system', 'drafts') THEN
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

INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, details)
VALUES ('system', 'db.migrate', 'succeeded', 'migration', 'db.migrate',
    '{"version": 20270122160000, "guarded_changes": ["forge.agent_parts_guard"]}');
