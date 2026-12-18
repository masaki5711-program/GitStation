-- Plan 23 phase 2 (ADR-0043 Amendment 2026-12-18): wiki pages and plan 13
-- documents are translated too, read from the knowledge search's document
-- rows (forge.search_entries, the default branch's tip, front matter
-- removed, classified at the tip — fail closed).
--
-- 1. forge.translation_jobs gains the subject kind `document` (the subject
--    is the project, the field `doc:<id>#<section>`). The constraint is
--    replaced at once (a derived table, small).
-- 2. forge.translation_sources (derived): the document rows the backfill
--    has enqueued, by the `indexed_at` it saw — a row indexed again (an
--    edit at the tip) is enqueued again; one that was not is never looked
--    at twice (no starvation of the per-run cap).
--      subject_kind     wiki_page | document
--      source_key       the document's path in the repository
--      seen_indexed_at  forge.search_entries.indexed_at when enqueued
ALTER TABLE forge.translation_jobs DROP CONSTRAINT translation_jobs_subject_kind;
ALTER TABLE forge.translation_jobs ADD CONSTRAINT translation_jobs_subject_kind
    CHECK (subject_kind IN ('merge_request', 'wiki_page', 'document'));

CREATE TABLE forge.translation_sources (
    subject_kind    text NOT NULL CONSTRAINT translation_sources_subject_kind
        CHECK (subject_kind IN ('wiki_page', 'document')),
    project_id      bigint NOT NULL REFERENCES forge.projects (id),
    source_key      text NOT NULL CONSTRAINT translation_sources_source_key
        CHECK (octet_length(source_key) BETWEEN 1 AND 1024),
    seen_indexed_at timestamptz NOT NULL,
    updated_at      timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT translation_sources_one PRIMARY KEY (subject_kind, project_id, source_key)
);
CREATE INDEX translation_sources_project ON forge.translation_sources (project_id);
GRANT SELECT, INSERT, UPDATE, DELETE ON forge.translation_sources TO forge_app;
GRANT SELECT ON forge.translation_sources TO forge_ro;

INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, details)
VALUES ('system', 'db.migrate', 'succeeded', 'migration', 'db.migrate',
    '{"version": 20270125100000, "guarded_changes": []}');
