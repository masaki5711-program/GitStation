-- ADR-0021 amendment 2026-12-02 (review): a link the directory sync made
-- is not trusted until the person's own signed token confirms it, and the
-- employee-number lookups get an index.
--
-- 1. forge.user_identities.directory_unverified (unaudited, like
--    last_login_at): true on an identity the worker's `directory_sync`
--    created from the PFS identity-api's unsigned list. The first sign-in
--    (and the portal's widget lookup) accepts such a link only when the
--    verified token's employee number equals the user's; the sign-in then
--    clears it in a change audited as `user.identity_verified`. The audit
--    trigger's `UPDATE OF` list does not name the column and the trigger is
--    re-created with it among the unaudited columns (tables.toml
--    unaudited_columns).
-- 2. users_employee_number_upper: the sign-in, the portal lookup and the
--    directory compare `upper(employee_number)`. Not unique: the exact
--    unique index users_employee_number allows two numbers differing only
--    in case, which the sign-in refuses as `employee_number_ambiguous`.

ALTER TABLE forge.user_identities
    ADD COLUMN directory_unverified boolean NOT NULL DEFAULT false;

GRANT UPDATE (directory_unverified) ON forge.user_identities TO forge_app;

DROP TRIGGER audited_change_present ON forge.user_identities;
CREATE CONSTRAINT TRIGGER audited_change_present
    AFTER INSERT OR DELETE OR UPDATE OF id, user_id, issuer, subject, linked_at
    ON forge.user_identities
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION forge.audited_change_present('user', 'user_id',
        'last_login_at,directory_unverified', '');
ALTER TABLE forge.user_identities ENABLE ALWAYS TRIGGER audited_change_present;

CREATE INDEX users_employee_number_upper ON forge.users (upper(employee_number))
    WHERE employee_number IS NOT NULL;

INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, details)
VALUES ('system', 'db.migrate', 'succeeded', 'migration', 'db.migrate',
    '{"version": 20270119143100, "guarded_changes": ["forge.user_identities.audited_change_present"]}');
