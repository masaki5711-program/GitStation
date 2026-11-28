-- Merge load test 2026-11-28 §9 item 4 (ADR-0037 Amendment 2026-11-29):
-- one target fan-out per landing. A merge-queue batch writes one
-- `repository.pushed` per merge (a→b, b→c, …); the refresh subscriber
-- skips the target fan-out of an event whose new tip an APPLIED merge of
-- the same project and target later moved on from (its `expected_old`):
-- the newer event checks every merge request against the live tip.
--
-- The index serves that lookup (project, target, expected_old) over the
-- applied attempts, once per handled push event. No column, constraint or
-- trigger changes; forge.merge_request_merges is not guarded (tables.toml:
-- guarded = false).
--
-- Locking: a plain CREATE INDEX (SHARE lock on forge.merge_request_merges
-- for the build: merges wait, reads continue). CONCURRENTLY is not
-- possible: sqlx runs each migration in a transaction.

CREATE INDEX merge_request_merges_continued
    ON forge.merge_request_merges (project_id, target_branch, expected_old)
    WHERE state = 'applied';

INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, details)
VALUES ('system', 'db.migrate', 'succeeded', 'migration', 'db.migrate',
    '{"version": 20270117100000, "guarded_changes": []}');
