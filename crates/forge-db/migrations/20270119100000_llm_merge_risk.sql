-- Plan 22 stage 1 (ADR-0017 Amendment 2026-12-02): the auto-merge AI risk
-- layer, recorded in shadow (auto-merge does not read it yet).
--
-- 1. The gateway's records gain the purpose `merge_risk` (the constraints
--    are replaced at once; the tables are derived records, small).
-- 2. forge.llm_merge_risk (derived, append-only: rows are inserted and
--    never updated; deleted only with the project by the purge) — per
--    merge request, head and prompt version one row per attempt: a head is
--    asked again only after an `unavailable` row (at most 3 attempts, with
--    a growing wait); any other outcome is final for the head:
--      attempt          1..3
--      outcome          assessed | unavailable | refused | empty
--      level / class    the checked answer (`assessed` only): ok | warn |
--                       stop, and leak | data_loss for warn / stop
--      evidence         the evidence that was found in the diff (jsonb
--                       array of {path, line, quote}); never the input
--      dropped_evidence / downgraded
--                       evidence items dropped (FG-LLM-0010) and whether a
--                       stop became a warn for lack of evidence
--      input_class      the input's class (confidential: the detail is
--                       withheld from agents)
--      hunks_sent / hunks_left_out / adjacent_left_out / hunk_cut / partial
--                       the input selection within the context budget:
--                       hunks left out (of them rule-adjacent ones), a hunk
--                       sent cut, and whether the model read less than the
--                       whole change (an `ok` then is never complete)
--      error_code       FG-LLM-0009 (unavailable) or FG-LLM-0005 (refused)
--      cause_code       the gateway's own code behind FG-LLM-0009
--      llm_request_id   the gateway's record (kept 90 days: SET NULL)
--      model            `name:tag` (NULL when nothing was asked)
--      request_id       the worker's request
ALTER TABLE forge.llm_requests DROP CONSTRAINT llm_requests_purpose;
ALTER TABLE forge.llm_requests ADD CONSTRAINT llm_requests_purpose
    CHECK (purpose IN ('mr_review', 'incident_diagnosis', 'approval_summary', 'ai_asset_draft',
                       'agent_recommend', 'merge_risk'));
ALTER TABLE forge.llm_advice DROP CONSTRAINT llm_advice_purpose;
ALTER TABLE forge.llm_advice ADD CONSTRAINT llm_advice_purpose
    CHECK (purpose IN ('mr_review', 'incident_diagnosis', 'approval_summary', 'ai_asset_draft',
                       'agent_recommend', 'merge_risk'));
ALTER TABLE forge.llm_advice_feedback DROP CONSTRAINT llm_advice_feedback_purpose;
ALTER TABLE forge.llm_advice_feedback ADD CONSTRAINT llm_advice_feedback_purpose
    CHECK (purpose IN ('mr_review', 'incident_diagnosis', 'approval_summary', 'ai_asset_draft',
                       'agent_recommend', 'merge_risk'));

CREATE TABLE forge.llm_merge_risk (
    id               bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    merge_request_id bigint NOT NULL REFERENCES forge.merge_requests (id),
    project_id       bigint NOT NULL REFERENCES forge.projects (id),
    head_sha         text NOT NULL CONSTRAINT llm_merge_risk_head_sha
        CHECK (head_sha ~ '^([0-9a-f]{40}|[0-9a-f]{64})$'),
    prompt_version   integer NOT NULL CONSTRAINT llm_merge_risk_prompt_version
        CHECK (prompt_version >= 1),
    attempt          smallint NOT NULL DEFAULT 1 CONSTRAINT llm_merge_risk_attempt
        CHECK (attempt BETWEEN 1 AND 3),
    outcome          text NOT NULL CONSTRAINT llm_merge_risk_outcome
        CHECK (outcome IN ('assessed', 'unavailable', 'refused', 'empty')),
    level            text CONSTRAINT llm_merge_risk_level
        CHECK (level IN ('ok', 'warn', 'stop')),
    class            text CONSTRAINT llm_merge_risk_class
        CHECK (class IN ('leak', 'data_loss')),
    evidence         jsonb NOT NULL DEFAULT '[]'::jsonb CONSTRAINT llm_merge_risk_evidence
        CHECK (jsonb_typeof(evidence) = 'array' AND jsonb_array_length(evidence) <= 5),
    dropped_evidence integer NOT NULL DEFAULT 0 CONSTRAINT llm_merge_risk_dropped
        CHECK (dropped_evidence >= 0),
    downgraded       boolean NOT NULL DEFAULT false,
    input_class      text NOT NULL CONSTRAINT llm_merge_risk_input_class
        CHECK (input_class IN ('public', 'internal', 'confidential')),
    hunks_sent       integer NOT NULL DEFAULT 0 CONSTRAINT llm_merge_risk_hunks_sent
        CHECK (hunks_sent >= 0),
    hunks_left_out   integer NOT NULL DEFAULT 0 CONSTRAINT llm_merge_risk_hunks_left_out
        CHECK (hunks_left_out >= 0),
    adjacent_left_out integer NOT NULL DEFAULT 0 CONSTRAINT llm_merge_risk_adjacent_left_out
        CHECK (adjacent_left_out >= 0),
    hunk_cut         boolean NOT NULL DEFAULT false,
    partial          boolean NOT NULL DEFAULT false,
    error_code       text CONSTRAINT llm_merge_risk_error_code
        CHECK (error_code ~ '^FG-[A-Z]+-[0-9]{4}$'),
    cause_code       text CONSTRAINT llm_merge_risk_cause_code
        CHECK (cause_code ~ '^FG-[A-Z]+-[0-9]{4}$'),
    llm_request_id   bigint REFERENCES forge.llm_requests (id) ON DELETE SET NULL,
    model            text CONSTRAINT llm_merge_risk_model
        CHECK (char_length(model) BETWEEN 1 AND 200),
    request_id       text NOT NULL CONSTRAINT llm_merge_risk_request_id
        CHECK (char_length(request_id) BETWEEN 1 AND 200),
    created_at       timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT llm_merge_risk_level_iff_assessed
        CHECK ((outcome = 'assessed') = (level IS NOT NULL)),
    CONSTRAINT llm_merge_risk_class_iff_raised
        CHECK ((level IN ('warn', 'stop')) = (class IS NOT NULL)
               OR (level IS NULL AND class IS NULL)),
    CONSTRAINT llm_merge_risk_unavailable_has_code
        CHECK (outcome <> 'unavailable' OR error_code IS NOT NULL),
    CONSTRAINT llm_merge_risk_partial_when_unread
        CHECK (partial OR (hunks_left_out = 0 AND NOT hunk_cut)),
    CONSTRAINT llm_merge_risk_one_per_attempt
        UNIQUE (merge_request_id, head_sha, prompt_version, attempt)
);
CREATE INDEX llm_merge_risk_project ON forge.llm_merge_risk (project_id);
CREATE INDEX llm_merge_risk_created_at ON forge.llm_merge_risk (created_at);
CREATE INDEX llm_merge_risk_llm_request ON forge.llm_merge_risk (llm_request_id)
    WHERE llm_request_id IS NOT NULL;
GRANT SELECT, INSERT, DELETE ON forge.llm_merge_risk TO forge_app;
GRANT SELECT ON forge.llm_merge_risk TO forge_ro;

INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, details)
VALUES ('system', 'db.migrate', 'succeeded', 'migration', 'db.migrate',
    '{"version": 20270119100000, "guarded_changes": []}');
