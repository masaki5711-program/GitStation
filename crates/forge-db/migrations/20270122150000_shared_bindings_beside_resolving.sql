-- 2026-12-07 (ADR-0016 Amendment 2026-12-07; plan 03 §7.1, plan 02 §2):
-- a binding that does not resolve work items (a shared spec repository,
-- read as AI reference material) may sit next to the project's resolving
-- binding. Only a second *resolving* binding stays refused: which kanflow
-- project `PBI-123` belongs to would be ambiguous; a shared binding
-- resolves nothing.
--
-- The deferred constraint trigger integration_bindings_resolving_alone
-- (20261129100000) keeps its name, timing and columns; its function now
-- refuses only two resolving rows on one project (SQLSTATE 23514), the
-- same backstop as the partial unique index
-- integration_bindings_one_resolving_per_project, which stays.
--
-- Append-only: 20261129100000 is not edited; the function is replaced.

CREATE OR REPLACE FUNCTION forge.integration_bindings_resolving_alone() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF (SELECT count(*) FROM forge.integration_bindings
        WHERE project_id = NEW.project_id AND resolves_work_items) > 1 THEN
        RAISE EXCEPTION USING ERRCODE = 'check_violation',
            CONSTRAINT = 'integration_bindings_resolving_alone',
            SCHEMA = TG_TABLE_SCHEMA, TABLE = TG_TABLE_NAME,
            MESSAGE = 'a project has at most one binding that resolves work items on forge.integration_bindings';
    END IF;
    RETURN NULL;
END
$$;
REVOKE ALL ON FUNCTION forge.integration_bindings_resolving_alone() FROM PUBLIC;

INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, details)
VALUES ('system', 'db.migrate', 'succeeded', 'migration', 'db.migrate',
    '{"version": 20270122150000, "guarded_changes": ["forge.integration_bindings_resolving_alone"]}');
