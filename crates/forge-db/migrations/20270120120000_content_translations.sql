-- Plan 23 (ADR-0043, ADR-0039 Amendment 2026-12-03): the content
-- translation — merge request titles, descriptions and notes, and wiki
-- pages, translated in the background by the local LLM's `Idle` tier.
--
-- 1. The gateway's records gain the purpose `translate` and the tier
--    `idle` (the constraints are replaced at once; derived records, small).
-- 2. forge.content_translations (derived): one translated chunk, shared by
--    every text that contains the same chunk —
--      chunk_sha256     SHA-256 of the normalized chunk (never the text)
--      source_lang / target_lang   ja | en | id, never equal
--      prompt_version / model / model_digest   what made it
--      body             the translation (placeholders restored)
--      input_class      the class of the source it was made from; a
--                       confidential one is withheld from agents
--      last_used_at     a finished job referenced it (the retention sweep
--                       drops rows unused for 30 days, plan 23 Q6)
--    One row per (chunk, target, prompt version, model digest).
-- 3. forge.translation_jobs (derived): what to translate — a reference to
--    the source (subject, field) and the hash of the text it saw, never
--    the text. One row per (subject, field, target); a new hash resets it.
--      state     pending | done | failed | skipped (same language or too
--                short: the row marks the field as seen) | stale
--      origin    on_demand (a person opened the page) | backfill
--      chunk_sha256s   the chunks of a done job (what keeps cache rows)
ALTER TABLE forge.llm_requests DROP CONSTRAINT llm_requests_purpose;
ALTER TABLE forge.llm_requests ADD CONSTRAINT llm_requests_purpose
    CHECK (purpose IN ('mr_review', 'incident_diagnosis', 'approval_summary', 'ai_asset_draft',
                       'agent_recommend', 'merge_risk', 'translate'));
ALTER TABLE forge.llm_requests DROP CONSTRAINT llm_requests_priority;
ALTER TABLE forge.llm_requests ADD CONSTRAINT llm_requests_priority
    CHECK (priority IN ('interactive', 'review', 'autofix', 'batch', 'idle'));
ALTER TABLE forge.llm_advice DROP CONSTRAINT llm_advice_purpose;
ALTER TABLE forge.llm_advice ADD CONSTRAINT llm_advice_purpose
    CHECK (purpose IN ('mr_review', 'incident_diagnosis', 'approval_summary', 'ai_asset_draft',
                       'agent_recommend', 'merge_risk', 'translate'));
ALTER TABLE forge.llm_advice_feedback DROP CONSTRAINT llm_advice_feedback_purpose;
ALTER TABLE forge.llm_advice_feedback ADD CONSTRAINT llm_advice_feedback_purpose
    CHECK (purpose IN ('mr_review', 'incident_diagnosis', 'approval_summary', 'ai_asset_draft',
                       'agent_recommend', 'merge_risk', 'translate'));

CREATE TABLE forge.content_translations (
    id             bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    chunk_sha256   text NOT NULL CONSTRAINT content_translations_chunk
        CHECK (chunk_sha256 ~ '^[0-9a-f]{64}$'),
    source_lang    text NOT NULL CONSTRAINT content_translations_source_lang
        CHECK (source_lang IN ('ja', 'en', 'id')),
    target_lang    text NOT NULL CONSTRAINT content_translations_target_lang
        CHECK (target_lang IN ('ja', 'en', 'id')),
    prompt_version integer NOT NULL CONSTRAINT content_translations_prompt_version
        CHECK (prompt_version >= 1),
    model          text NOT NULL CONSTRAINT content_translations_model
        CHECK (char_length(model) BETWEEN 1 AND 200),
    model_digest   text NOT NULL CONSTRAINT content_translations_model_digest
        CHECK (model_digest ~ '^[0-9a-f]{64}$'),
    body           text NOT NULL CONSTRAINT content_translations_body
        CHECK (char_length(body) BETWEEN 1 AND 20000),
    input_class    text NOT NULL CONSTRAINT content_translations_input_class
        CHECK (input_class IN ('public', 'internal', 'confidential')),
    llm_request_id bigint REFERENCES forge.llm_requests (id) ON DELETE SET NULL,
    created_at     timestamptz NOT NULL DEFAULT now(),
    last_used_at   timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT content_translations_other_language CHECK (source_lang <> target_lang),
    CONSTRAINT content_translations_one
        UNIQUE (chunk_sha256, target_lang, prompt_version, model_digest)
);
CREATE INDEX content_translations_last_used ON forge.content_translations (last_used_at);
CREATE INDEX content_translations_llm_request ON forge.content_translations (llm_request_id)
    WHERE llm_request_id IS NOT NULL;
GRANT SELECT, INSERT, UPDATE, DELETE ON forge.content_translations TO forge_app;
GRANT SELECT ON forge.content_translations TO forge_ro;

CREATE TABLE forge.translation_jobs (
    id              bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    subject_kind    text NOT NULL CONSTRAINT translation_jobs_subject_kind
        CHECK (subject_kind IN ('merge_request', 'wiki_page')),
    -- The merge request's id, or the wiki project's id.
    subject_id      bigint NOT NULL CONSTRAINT translation_jobs_subject_id CHECK (subject_id > 0),
    project_id      bigint NOT NULL REFERENCES forge.projects (id),
    -- `title`, `description`, `note:<id>`, or `page:<path>`.
    field           text NOT NULL CONSTRAINT translation_jobs_field
        CHECK (char_length(field) BETWEEN 1 AND 600),
    source_sha256   text NOT NULL CONSTRAINT translation_jobs_source
        CHECK (source_sha256 ~ '^[0-9a-f]{64}$'),
    target_lang     text NOT NULL CONSTRAINT translation_jobs_target_lang
        CHECK (target_lang IN ('ja', 'en', 'id')),
    origin          text NOT NULL CONSTRAINT translation_jobs_origin
        CHECK (origin IN ('on_demand', 'backfill')),
    state           text NOT NULL DEFAULT 'pending' CONSTRAINT translation_jobs_state
        CHECK (state IN ('pending', 'done', 'failed', 'skipped', 'stale')),
    attempts        smallint NOT NULL DEFAULT 0 CONSTRAINT translation_jobs_attempts
        CHECK (attempts BETWEEN 0 AND 100),
    next_attempt_at timestamptz NOT NULL DEFAULT now(),
    chunk_sha256s   text[] NOT NULL DEFAULT '{}' CONSTRAINT translation_jobs_chunks
        CHECK (cardinality(chunk_sha256s) <= 1000),
    input_class     text NOT NULL DEFAULT 'internal' CONSTRAINT translation_jobs_input_class
        CHECK (input_class IN ('public', 'internal', 'confidential')),
    last_error      text CONSTRAINT translation_jobs_last_error
        CHECK (last_error ~ '^FG-[A-Z]+-[0-9]{4}$'),
    requested_by    bigint REFERENCES forge.users (id),
    -- When a person last asked for this job (the request route's limit).
    requested_at    timestamptz,
    -- `name:tag` of the model that finished the job (the reader shows the
    -- job's own model and time, never another subject's).
    model           text CONSTRAINT translation_jobs_model
        CHECK (char_length(model) BETWEEN 1 AND 200),
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT translation_jobs_one UNIQUE (subject_kind, subject_id, field, target_lang)
);
CREATE INDEX translation_jobs_due ON forge.translation_jobs (state, origin, next_attempt_at)
    WHERE state = 'pending';
CREATE INDEX translation_jobs_project ON forge.translation_jobs (project_id);
CREATE INDEX translation_jobs_requests ON forge.translation_jobs (requested_by, requested_at)
    WHERE requested_at IS NOT NULL;
CREATE INDEX translation_jobs_chunks ON forge.translation_jobs USING gin (chunk_sha256s);
GRANT SELECT, INSERT, UPDATE, DELETE ON forge.translation_jobs TO forge_app;
GRANT SELECT ON forge.translation_jobs TO forge_ro;

-- 4. forge.translation_state (operational, one row): the last reason the
--    worker held (`forge doctor`'s `llm.translate`).
CREATE TABLE forge.translation_state (
    id           smallint PRIMARY KEY CONSTRAINT translation_state_one CHECK (id = 1),
    last_hold    text NOT NULL CONSTRAINT translation_state_last_hold
        CHECK (last_hold ~ '^[a-z_]{1,40}$'),
    last_hold_at timestamptz NOT NULL DEFAULT now()
);
GRANT SELECT, INSERT, UPDATE, DELETE ON forge.translation_state TO forge_app;
GRANT SELECT ON forge.translation_state TO forge_ro;

INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, details)
VALUES ('system', 'db.migrate', 'succeeded', 'migration', 'db.migrate',
    '{"version": 20270120120000, "guarded_changes": []}');
