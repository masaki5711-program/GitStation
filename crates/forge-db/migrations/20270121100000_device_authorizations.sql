-- Plan 24 P1 (ADR-0044, ADR-0019 Amendment 2026-12-04): connecting a PC
-- once — by the browser loopback flow (primary: a one-time code redirected
-- to 127.0.0.1 / [::1], bound to a PKCE S256 challenge) or by the RFC 8628
-- device code (fallback without a local browser) — and the tokens bound to
-- it.
--
-- 1. forge.devices: one row per connected PC of a user. Audited on the
--    owner ('user', user_id): device.created (with the authorization's
--    consumption) / device.revoked. last_seen_at is unaudited (the last use
--    of one of its tokens). Its identity (user, name, created_at,
--    created_request_id) never changes; revoked_at is set once and never
--    cleared (devices_guard). No DELETE: a removed PC stays as history.
--
-- 2. forge.device_authorizations: one row per authorization, of a kind:
--    `device_code` — device_code_hash = sha256 of the 256-bit device code
--    the PC polls with, user_code 8 letters of BCDFGHJKLMNPQRSTVWXZ (unique
--    among the pending rows), at most 10 minutes; `loopback` — written by
--    the person's approval in the browser (pending -> approved in that one
--    change), auth_code_hash = sha256 of the 256-bit one-time code
--    redirected to redirect_host:redirect_port (only 127.0.0.1 or [::1],
--    an unprivileged port), code_challenge the PC's PKCE S256 challenge, at
--    most 5 minutes. forge_ro reads no hash, no user code, no challenge. It moves only pending -> approved / denied /
--    expired and approved -> consumed / expired; a finished row never
--    changes (device_authorizations_guard). approved_by / approved_ip /
--    decided_at are written by the approval (decided_at by a denial too),
--    device_id and consumed_at by the consumption. last_polled_at (the
--    slow_down check) and failed_exchanges (wrong loopback exchanges; the
--    third expires the code) are unaudited. Audited on ('device_authorization',
--    id): device_authorization.started / .approved / .denied / .expired /
--    .consumed.
--
-- 3. forge.tokens gains device_id (the PC the token belongs to) and
--    replaces_token_id (the token a rotation replaces; at most one
--    replacement per token). tokens_device_guard: both never change; a
--    device token belongs to its device's owner and only to a device that
--    is not revoked; a replacement keeps the replaced token's owner,
--    device, name, scopes and is_agent. tokens_revoked_reason gains
--    'rotated' and 'device_revoked'. The audit trigger is re-created with
--    the new columns (README); forge_ro reads them.
--
-- Locking: ALTER TABLE forge.tokens takes ACCESS EXCLUSIVE briefly (nullable
-- columns without default; the replaced CHECK scans the small table once).

CREATE TABLE forge.devices (
    id                  bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id             bigint NOT NULL REFERENCES forge.users (id),
    name                text NOT NULL CONSTRAINT devices_name
        CHECK (char_length(name) BETWEEN 1 AND 100 AND name !~ '[[:cntrl:]]'),
    created_at          timestamptz NOT NULL DEFAULT now(),
    last_seen_at        timestamptz,
    revoked_at          timestamptz,
    created_request_id  text NOT NULL CONSTRAINT devices_created_request_id
        CHECK (length(created_request_id) BETWEEN 1 AND 128)
);
-- The owner's list of connected PCs.
CREATE INDEX devices_user ON forge.devices (user_id, created_at);

CREATE FUNCTION forge.devices_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'a device on forge.devices is never deleted';
    END IF;
    IF NEW.id IS DISTINCT FROM OLD.id
       OR NEW.user_id IS DISTINCT FROM OLD.user_id
       OR NEW.name IS DISTINCT FROM OLD.name
       OR NEW.created_at IS DISTINCT FROM OLD.created_at
       OR NEW.created_request_id IS DISTINCT FROM OLD.created_request_id THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'the identity of a device on forge.devices never changes';
    END IF;
    IF OLD.revoked_at IS NOT NULL AND NEW.revoked_at IS DISTINCT FROM OLD.revoked_at THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'a revoked device on forge.devices stays revoked';
    END IF;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION forge.devices_guard() FROM PUBLIC;
CREATE TRIGGER devices_forward BEFORE DELETE OR UPDATE ON forge.devices
    FOR EACH ROW EXECUTE FUNCTION forge.devices_guard();
ALTER TABLE forge.devices ENABLE ALWAYS TRIGGER devices_forward;

CREATE CONSTRAINT TRIGGER audited_change_present
    AFTER INSERT OR DELETE OR UPDATE OF id, user_id, name, created_at, revoked_at,
        created_request_id
    ON forge.devices
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION forge.audited_change_present('user', 'user_id', 'last_seen_at', '');
ALTER TABLE forge.devices ENABLE ALWAYS TRIGGER audited_change_present;

CREATE TABLE forge.device_authorizations (
    id                   bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    kind                 text NOT NULL CONSTRAINT device_authorizations_kind
        CHECK (kind IN ('loopback', 'device_code')),
    device_code_hash     bytea CONSTRAINT device_authorizations_device_code_hash
        CHECK (octet_length(device_code_hash) = 32),
    user_code            text COLLATE "C" CONSTRAINT device_authorizations_user_code
        CHECK (user_code ~ '^[BCDFGHJKLMNPQRSTVWXZ]{8}$'),
    auth_code_hash       bytea CONSTRAINT device_authorizations_auth_code_hash
        CHECK (octet_length(auth_code_hash) = 32),
    code_challenge       text COLLATE "C" CONSTRAINT device_authorizations_code_challenge
        CHECK (code_challenge ~ '^[A-Za-z0-9_-]{43}$'),
    redirect_host        text COLLATE "C" CONSTRAINT device_authorizations_redirect_host
        CHECK (redirect_host IN ('127.0.0.1', '[::1]')),
    redirect_port        integer CONSTRAINT device_authorizations_redirect_port
        CHECK (redirect_port BETWEEN 1024 AND 65535),
    state                text NOT NULL DEFAULT 'pending' CONSTRAINT device_authorizations_state
        CHECK (state IN ('pending', 'approved', 'denied', 'expired', 'consumed')),
    client_name          text NOT NULL CONSTRAINT device_authorizations_client_name
        CHECK (char_length(client_name) BETWEEN 1 AND 80 AND client_name !~ '[[:cntrl:]]'),
    requested_ip         inet,
    created_at           timestamptz NOT NULL DEFAULT now(),
    expires_at           timestamptz NOT NULL,
    last_polled_at       timestamptz,
    failed_exchanges     smallint NOT NULL DEFAULT 0
        CONSTRAINT device_authorizations_failed_exchanges CHECK (failed_exchanges BETWEEN 0 AND 10),
    approved_by          bigint REFERENCES forge.users (id),
    approved_ip          inet,
    decided_at           timestamptz,
    device_id            bigint REFERENCES forge.devices (id),
    consumed_at          timestamptz,
    created_request_id   text NOT NULL CONSTRAINT device_authorizations_created_request_id
        CHECK (length(created_request_id) BETWEEN 1 AND 128),
    decided_request_id   text CONSTRAINT device_authorizations_decided_request_id
        CHECK (length(decided_request_id) BETWEEN 1 AND 128),
    consumed_request_id  text CONSTRAINT device_authorizations_consumed_request_id
        CHECK (length(consumed_request_id) BETWEEN 1 AND 128),
    CONSTRAINT device_authorizations_device_code_hash_key UNIQUE (device_code_hash),
    CONSTRAINT device_authorizations_auth_code_hash_key UNIQUE (auth_code_hash),
    -- Each kind has exactly its own secret and fields.
    CONSTRAINT device_authorizations_kind_fields CHECK (
        (kind = 'device_code' AND device_code_hash IS NOT NULL AND user_code IS NOT NULL
         AND auth_code_hash IS NULL AND code_challenge IS NULL AND redirect_host IS NULL
         AND redirect_port IS NULL)
        OR (kind = 'loopback' AND auth_code_hash IS NOT NULL AND code_challenge IS NOT NULL
            AND redirect_host IS NOT NULL AND redirect_port IS NOT NULL
            AND device_code_hash IS NULL AND user_code IS NULL)),
    CONSTRAINT device_authorizations_lifetime
        CHECK (expires_at > created_at AND expires_at <= created_at
               + CASE kind WHEN 'loopback' THEN interval '5 minutes' ELSE interval '10 minutes' END),
    -- Who approved exists exactly from the approval on (an approved row may
    -- still expire unconsumed).
    CONSTRAINT device_authorizations_approved
        CHECK ((approved_by IS NOT NULL) = (state IN ('approved', 'consumed')
               OR (state = 'expired' AND decided_at IS NOT NULL))),
    CONSTRAINT device_authorizations_decided
        CHECK ((decided_at IS NULL) = (decided_request_id IS NULL)
               AND (state NOT IN ('approved', 'denied', 'consumed') OR decided_at IS NOT NULL)),
    CONSTRAINT device_authorizations_consumed
        CHECK ((device_id IS NOT NULL) = (state = 'consumed')
               AND (consumed_at IS NOT NULL) = (state = 'consumed')
               AND (consumed_request_id IS NOT NULL) = (state = 'consumed'))
);
-- A user code names one pending authorization at a time (the approval
-- looks it up; a collision at the start draws another code).
CREATE UNIQUE INDEX device_authorizations_pending_user_code
    ON forge.device_authorizations (user_code) WHERE state = 'pending';
-- An approver's history.
CREATE INDEX device_authorizations_approved_by ON forge.device_authorizations (approved_by)
    WHERE approved_by IS NOT NULL;
-- The worker's expiry sweep (open rows past their time).
CREATE INDEX device_authorizations_open_expiry ON forge.device_authorizations (expires_at)
    WHERE state IN ('pending', 'approved');

CREATE FUNCTION forge.device_authorizations_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'an authorization on forge.device_authorizations is never deleted';
    END IF;
    IF TG_OP = 'INSERT' THEN
        IF NEW.state <> 'pending' THEN
            RAISE EXCEPTION USING ERRCODE = 'XF001',
                MESSAGE = 'an authorization on forge.device_authorizations starts pending';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.id IS DISTINCT FROM OLD.id
       OR NEW.kind IS DISTINCT FROM OLD.kind
       OR NEW.device_code_hash IS DISTINCT FROM OLD.device_code_hash
       OR NEW.user_code IS DISTINCT FROM OLD.user_code
       OR NEW.auth_code_hash IS DISTINCT FROM OLD.auth_code_hash
       OR NEW.code_challenge IS DISTINCT FROM OLD.code_challenge
       OR NEW.redirect_host IS DISTINCT FROM OLD.redirect_host
       OR NEW.redirect_port IS DISTINCT FROM OLD.redirect_port
       OR NEW.client_name IS DISTINCT FROM OLD.client_name
       OR NEW.requested_ip IS DISTINCT FROM OLD.requested_ip
       OR NEW.created_at IS DISTINCT FROM OLD.created_at
       OR NEW.expires_at IS DISTINCT FROM OLD.expires_at
       OR NEW.created_request_id IS DISTINCT FROM OLD.created_request_id THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'the identity of an authorization on forge.device_authorizations never changes';
    END IF;
    IF OLD.decided_at IS NOT NULL
       AND (NEW.approved_by IS DISTINCT FROM OLD.approved_by
            OR NEW.approved_ip IS DISTINCT FROM OLD.approved_ip
            OR NEW.decided_at IS DISTINCT FROM OLD.decided_at
            OR NEW.decided_request_id IS DISTINCT FROM OLD.decided_request_id) THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'a decided authorization on forge.device_authorizations keeps its decision';
    END IF;
    IF NEW.state = OLD.state THEN
        -- Only the unaudited poll time and failure count (never down) may
        -- change without a transition, and never on a finished row.
        IF OLD.state IN ('denied', 'expired', 'consumed') AND NEW IS DISTINCT FROM OLD THEN
            RAISE EXCEPTION USING ERRCODE = 'XF001',
                MESSAGE = 'a finished authorization on forge.device_authorizations never changes';
        END IF;
        IF NEW.approved_by IS DISTINCT FROM OLD.approved_by
           OR NEW.approved_ip IS DISTINCT FROM OLD.approved_ip
           OR NEW.decided_at IS DISTINCT FROM OLD.decided_at
           OR NEW.decided_request_id IS DISTINCT FROM OLD.decided_request_id
           OR NEW.device_id IS DISTINCT FROM OLD.device_id
           OR NEW.consumed_at IS DISTINCT FROM OLD.consumed_at
           OR NEW.consumed_request_id IS DISTINCT FROM OLD.consumed_request_id
           OR NEW.failed_exchanges < OLD.failed_exchanges THEN
            RAISE EXCEPTION USING ERRCODE = 'XF001',
                MESSAGE = 'an authorization on forge.device_authorizations changes only by a transition';
        END IF;
        RETURN NEW;
    END IF;
    IF NOT ((OLD.state = 'pending' AND NEW.state IN ('approved', 'denied', 'expired'))
            OR (OLD.state = 'approved' AND NEW.state IN ('consumed', 'expired'))) THEN
        RAISE EXCEPTION USING ERRCODE = 'XF001',
            MESSAGE = 'an authorization on forge.device_authorizations only moves pending -> approved / denied / expired, approved -> consumed / expired';
    END IF;
    IF NEW.state = 'consumed' AND NOT EXISTS (
        SELECT 1 FROM forge.devices d
        WHERE d.id = NEW.device_id AND d.user_id = NEW.approved_by AND d.revoked_at IS NULL) THEN
        RAISE EXCEPTION USING ERRCODE = 'check_violation',
            CONSTRAINT = 'device_authorizations_device_owner',
            SCHEMA = TG_TABLE_SCHEMA, TABLE = TG_TABLE_NAME,
            MESSAGE = 'a consumed authorization on forge.device_authorizations names a live device of its approver';
    END IF;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION forge.device_authorizations_guard() FROM PUBLIC;
CREATE TRIGGER device_authorizations_forward
    BEFORE INSERT OR DELETE OR UPDATE ON forge.device_authorizations
    FOR EACH ROW EXECUTE FUNCTION forge.device_authorizations_guard();
ALTER TABLE forge.device_authorizations ENABLE ALWAYS TRIGGER device_authorizations_forward;

CREATE CONSTRAINT TRIGGER audited_change_present
    AFTER INSERT OR DELETE OR UPDATE OF id, kind, device_code_hash, user_code, auth_code_hash,
        code_challenge, redirect_host, redirect_port, state, client_name,
        requested_ip, created_at, expires_at, approved_by, approved_ip, decided_at, device_id,
        consumed_at, created_request_id, decided_request_id, consumed_request_id
    ON forge.device_authorizations
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION forge.audited_change_present('device_authorization', 'id', 'last_polled_at,failed_exchanges', '');
ALTER TABLE forge.device_authorizations ENABLE ALWAYS TRIGGER audited_change_present;

-- ── 3. tokens bound to a device ────────────────────────────────────────
ALTER TABLE forge.tokens ADD COLUMN device_id bigint REFERENCES forge.devices (id);
ALTER TABLE forge.tokens ADD COLUMN replaces_token_id bigint REFERENCES forge.tokens (id);
ALTER TABLE forge.tokens ADD CONSTRAINT tokens_replacement_on_device
    CHECK (replaces_token_id IS NULL OR device_id IS NOT NULL);
-- A token is replaced at most once.
CREATE UNIQUE INDEX tokens_replaces_once ON forge.tokens (replaces_token_id)
    WHERE replaces_token_id IS NOT NULL;
-- A device's tokens (the device's revocation, its list).
CREATE INDEX tokens_device ON forge.tokens (device_id) WHERE device_id IS NOT NULL;

CREATE FUNCTION forge.tokens_device_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF NEW.device_id IS DISTINCT FROM OLD.device_id
           OR NEW.replaces_token_id IS DISTINCT FROM OLD.replaces_token_id THEN
            RAISE EXCEPTION USING ERRCODE = 'XF001',
                MESSAGE = 'the device of a token on forge.tokens never changes';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.device_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM forge.devices d
        WHERE d.id = NEW.device_id AND d.user_id = NEW.user_id AND d.revoked_at IS NULL) THEN
        RAISE EXCEPTION USING ERRCODE = 'check_violation',
            CONSTRAINT = 'tokens_device_owner',
            SCHEMA = TG_TABLE_SCHEMA, TABLE = TG_TABLE_NAME,
            MESSAGE = 'a token on forge.tokens belongs to a live device of its owner';
    END IF;
    IF NEW.replaces_token_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM forge.tokens o
        WHERE o.id = NEW.replaces_token_id AND o.user_id = NEW.user_id
          AND o.device_id = NEW.device_id AND o.name = NEW.name
          AND o.scopes = NEW.scopes AND o.is_agent = NEW.is_agent) THEN
        RAISE EXCEPTION USING ERRCODE = 'check_violation',
            CONSTRAINT = 'tokens_replacement_same',
            SCHEMA = TG_TABLE_SCHEMA, TABLE = TG_TABLE_NAME,
            MESSAGE = 'a replacement on forge.tokens keeps the owner, device, name, scopes and is_agent';
    END IF;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION forge.tokens_device_guard() FROM PUBLIC;
CREATE TRIGGER tokens_device_guard BEFORE INSERT OR UPDATE OF device_id, replaces_token_id
    ON forge.tokens
    FOR EACH ROW EXECUTE FUNCTION forge.tokens_device_guard();
ALTER TABLE forge.tokens ENABLE ALWAYS TRIGGER tokens_device_guard;

DROP TRIGGER audited_change_present ON forge.tokens;
CREATE CONSTRAINT TRIGGER audited_change_present
    AFTER INSERT OR DELETE OR UPDATE OF id, user_id, public_id, secret_sha256, name, scopes,
        created_at, expires_at, revoked_at, revoked_reason, is_agent, issued_by_user_id,
        device_id, replaces_token_id
    ON forge.tokens
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION forge.audited_change_present('user', 'user_id', 'last_used_at', '');
ALTER TABLE forge.tokens ENABLE ALWAYS TRIGGER audited_change_present;

-- NOT VALID then VALIDATE: the ADD takes only a brief lock and the scan of
-- the existing rows runs under SHARE UPDATE EXCLUSIVE (tokens stay usable).
ALTER TABLE forge.tokens DROP CONSTRAINT tokens_revoked_reason;
ALTER TABLE forge.tokens ADD CONSTRAINT tokens_revoked_reason CHECK (
    revoked_reason IS NULL
    OR revoked_reason IN ('revoked', 'user_disabled', 'restore', 'rotated', 'device_revoked'))
    NOT VALID;
ALTER TABLE forge.tokens VALIDATE CONSTRAINT tokens_revoked_reason;

-- ── grants ─────────────────────────────────────────────────────────────
GRANT SELECT ON forge.devices TO forge_app;
GRANT INSERT (user_id, name, created_request_id) ON forge.devices TO forge_app;
GRANT UPDATE (last_seen_at, revoked_at) ON forge.devices TO forge_app;
GRANT SELECT ON forge.devices TO forge_ro;

GRANT SELECT ON forge.device_authorizations TO forge_app;
GRANT INSERT (kind, device_code_hash, user_code, auth_code_hash, code_challenge, redirect_host,
    redirect_port, client_name, requested_ip, expires_at, created_request_id)
    ON forge.device_authorizations TO forge_app;
GRANT UPDATE (state, last_polled_at, failed_exchanges, approved_by, approved_ip, decided_at, device_id,
    consumed_at, decided_request_id, consumed_request_id)
    ON forge.device_authorizations TO forge_app;
GRANT SELECT (id, kind, redirect_host, redirect_port, state, client_name, requested_ip,
    created_at, expires_at, last_polled_at, failed_exchanges,
    approved_by, approved_ip, decided_at, device_id, consumed_at, created_request_id,
    decided_request_id, consumed_request_id) ON forge.device_authorizations TO forge_ro;

GRANT SELECT (device_id, replaces_token_id) ON forge.tokens TO forge_ro;

INSERT INTO forge_audit.guarded_objects (object_type, object_identity) VALUES
    ('function', 'forge.devices_guard()'),
    ('trigger', 'devices_forward on forge.devices'),
    ('trigger', 'audited_change_present on forge.devices'),
    ('function', 'forge.device_authorizations_guard()'),
    ('trigger', 'device_authorizations_forward on forge.device_authorizations'),
    ('trigger', 'audited_change_present on forge.device_authorizations'),
    ('function', 'forge.tokens_device_guard()'),
    ('trigger', 'tokens_device_guard on forge.tokens')
ON CONFLICT DO NOTHING;

INSERT INTO forge.audit_log (actor_kind, action, outcome, resource_type, request_id, details)
VALUES ('system', 'db.migrate', 'succeeded', 'migration', 'db.migrate',
    '{"version": 20270121100000, "guarded_changes": ["forge.devices_guard", "forge.devices.devices_forward", "forge.devices.audited_change_present", "forge.device_authorizations_guard", "forge.device_authorizations.device_authorizations_forward", "forge.device_authorizations.audited_change_present", "forge.tokens_device_guard", "forge.tokens.tokens_device_guard", "forge.tokens.audited_change_present"]}');
