-- Plan 16 A5b (ADR-0032 Amendment A5b): the server-decided hook test of an
-- agent part — one fixed CI job (forge_agent::hook_test) the part's author
-- cannot change, run on the tagged commit before the version may be
-- published.
--
-- forge.ci_pipelines gains source 'hook_test': the test's own pipeline
-- (ref = the parts repository's default branch, sha = the tagged commit,
-- definition_hash = sha256 of forge_agent::hook_test::definition(image),
-- never protected, no merge request, never deduplicated by
-- `ci_pipelines_once`). It is written by forge_db::agent_marketplace::
-- start_hook_test only, never planned from `.forge-ci.yml`, and is no
-- "newest pipeline" of the commit for the publish check (FG-AGENT-0004)
-- nor for the `ci/pipeline` commit check.
--
-- forge.agent_hook_tests (derived): which part directory (slug) a
-- `hook_test` pipeline tests. One per (project, slug, sha)
-- (`agent_hook_tests_once`): a repeated publish meets the same test; a
-- failed one is retried as a pipeline (`gstn ci retry`), never started
-- twice. The runner's claim reads `slug` from here (the container's
-- FORGE_HOOK_TEST_PART). requested_by is the person whose publish started
-- it (audited as `agent_part.hook_test_started` in the same transaction).
-- Deleted with the project by the purge (it points at the pipeline).
--
-- Locking: CREATE TABLE takes no lock on existing tables beyond the
-- foreign keys' SHARE ROW EXCLUSIVE on forge.projects, forge.ci_pipelines
-- and forge.users (brief, no rewrite). The new CHECK on ci_pipelines is
-- added NOT VALID and validated before the old one goes (no constraint
-- gap); VALIDATE reads the table under SHARE UPDATE EXCLUSIVE (writes
-- continue).

CREATE TABLE forge.agent_hook_tests (
    id            bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    project_id    bigint NOT NULL REFERENCES forge.projects (id),
    slug          text NOT NULL CONSTRAINT agent_hook_tests_slug
        CHECK (slug ~ '^[a-z0-9]([a-z0-9-]{0,62}[a-z0-9])?$'),
    sha           text NOT NULL CONSTRAINT agent_hook_tests_sha
        CHECK (sha ~ '^([0-9a-f]{40}|[0-9a-f]{64})$'),
    pipeline_id   bigint NOT NULL REFERENCES forge.ci_pipelines (id),
    requested_by  bigint NOT NULL REFERENCES forge.users (id),
    request_id    text NOT NULL CONSTRAINT agent_hook_tests_request_id
        CHECK (octet_length(request_id) BETWEEN 1 AND 128),
    created_at    timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT agent_hook_tests_one_pipeline UNIQUE (pipeline_id)
);
-- One test per part directory and commit (module comment); also the
-- publish check's lookup.
CREATE UNIQUE INDEX agent_hook_tests_once ON forge.agent_hook_tests (project_id, slug, sha);
CREATE INDEX agent_hook_tests_requested_by ON forge.agent_hook_tests (requested_by);

GRANT SELECT, INSERT, UPDATE, DELETE ON forge.agent_hook_tests TO forge_app;
GRANT SELECT ON forge.agent_hook_tests TO forge_ro;

ALTER TABLE forge.ci_pipelines ADD CONSTRAINT ci_pipelines_source_a5b
    CHECK (source IN ('push', 'merge_request', 'schedule', 'manual', 'merge_queue', 'autofix',
                      'hook_test'))
    NOT VALID;
ALTER TABLE forge.ci_pipelines VALIDATE CONSTRAINT ci_pipelines_source_a5b;
ALTER TABLE forge.ci_pipelines DROP CONSTRAINT ci_pipelines_source;
ALTER TABLE forge.ci_pipelines RENAME CONSTRAINT ci_pipelines_source_a5b TO ci_pipelines_source;

INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, details)
VALUES ('system', 'db.migrate', 'succeeded', 'migration', 'db.migrate',
    '{"version": 20270118100000, "guarded_changes": []}');
