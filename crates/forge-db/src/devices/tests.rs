//! Plan 24 P1 (ADR-0044): device authorizations, device tokens, rotation and
//! revocation against a migrated database. Inspection uses a superuser
//! connection (the read pool sees neither code hashes nor user codes).

use std::net::{IpAddr, Ipv4Addr};

use forge_core::device_code;
use forge_core::{RequestId, Scope};
use sqlx::postgres::PgConnection;

use super::*;
use crate::audited_tests::audit;
use crate::test_support::*;
use crate::tokens::{authenticate, NewToken};
use crate::users::{self, NewUser};

const PC_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3));
const BROWSER_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 4));

fn rid(request: &str) -> RequestId {
    RequestId::parse(request).expect("request id")
}

/// The PC's anonymous request.
fn pc(request: &str) -> ChangeContext {
    let mut ctx = ChangeContext::new(Actor::Anonymous, rid(request));
    ctx.source_ip = Some(PC_IP);
    ctx
}

/// The person's session request.
fn person(user: UserId, request: &str, ip: IpAddr) -> ChangeContext {
    let mut ctx = ChangeContext::new(Actor::User(user), rid(request));
    ctx.source_ip = Some(ip);
    ctx
}

fn system(request: &str) -> ChangeContext {
    ChangeContext::new(Actor::System, rid(request))
}

async fn human(t: &FreshDb, name: &str) -> UserId {
    users::create(
        &t.db,
        &system(&format!("req-user-{name}")),
        &NewUser::human(name, "Someone", &format!("{name}@example.test")),
    )
    .await
    .expect("create user")
    .user_id
}

async fn started(t: &FreshDb, request: &str) -> Started {
    start(&t.db, &pc(request), "build-pc-01")
        .await
        .expect("start")
}

async fn approve(t: &FreshDb, user: UserId, s: &Started, request: &str) -> Decided {
    decide(
        &t.db,
        &person(user, request, PC_IP),
        user,
        &s.user_code,
        Decision::Approve,
    )
    .await
    .expect("approve")
}

/// Start, approve and poll once: the device and its two tokens.
async fn connect(t: &FreshDb, user: UserId, tag: &str) -> Connected {
    let s = started(t, &format!("req-{tag}-start")).await;
    approve(t, user, &s, &format!("req-{tag}-approve")).await;
    match poll(&t.db, &pc(&format!("req-{tag}-poll")), &s.device_code)
        .await
        .expect("poll")
    {
        Poll::Connected(c) => c,
        other @ (Poll::Pending | Poll::SlowDown | Poll::Denied | Poll::Expired) => {
            panic!("expected the tokens, got {other:?}")
        }
    }
}

async fn state_of(su: &mut PgConnection, id: i64) -> String {
    sqlx::query_scalar("SELECT state FROM forge.device_authorizations WHERE id = $1")
        .bind(id)
        .fetch_one(su)
        .await
        .expect("state")
}

/// Run `stmt` as the superuser with an audit row for `resource` in the
/// same transaction; the SQLSTATE of a refusal.
async fn su_try(su: &mut PgConnection, resource: (&str, i64), stmt: &str) -> Option<String> {
    let batch = format!(
        "BEGIN; {}; {stmt}; COMMIT",
        audit(resource.0, resource.1, "succeeded")
    );
    let result = sqlx::raw_sql(&batch).execute(&mut *su).await;
    match result {
        Ok(_) => None,
        Err(e) => {
            sqlx::raw_sql("ROLLBACK")
                .execute(&mut *su)
                .await
                .expect("rollback");
            Some(
                e.as_database_error()
                    .and_then(|d| d.code())
                    .map_or_else(|| format!("not a database error: {e}"), |c| c.into_owned()),
            )
        }
    }
}

async fn su_ok(su: &mut PgConnection, resource: (&str, i64), stmt: &str) {
    assert_eq!(su_try(su, resource, stmt).await, None, "{stmt}");
}

/// Forget the last poll, so the next one is not `slow_down`.
async fn forget_poll(su: &mut PgConnection) {
    sqlx::query(
        "UPDATE forge.device_authorizations SET last_polled_at = NULL \
         WHERE state IN ('pending', 'approved')",
    )
    .execute(su)
    .await
    .expect("forget poll");
}

/// Move a token's expiry to `days` from now (an audited change).
async fn expire_in(su: &mut PgConnection, user: UserId, token_id: i64, days: i64) {
    su_ok(
        su,
        ("user", user.get()),
        &format!(
            "UPDATE forge.tokens SET expires_at = now() + interval '{days} days' WHERE id = {token_id}"
        ),
    )
    .await;
}

async fn revoked_reason(su: &mut PgConnection, token_id: i64) -> Option<String> {
    sqlx::query_scalar("SELECT revoked_reason FROM forge.tokens WHERE id = $1")
        .bind(token_id)
        .fetch_one(su)
        .await
        .expect("reason")
}

#[tokio::test]
async fn device_authorization_moves_only_pending_to_approved_denied_expired_consumed() {
    let t = FreshDb::migrated().await;
    let alice = human(&t, "alice").await;
    let mut su = t.superuser().await;

    // pending -> approved -> consumed.
    let a = started(&t, "req-sm-a1").await;
    assert_eq!(state_of(&mut su, a.authorization_id).await, "pending");
    assert!(matches!(
        poll(&t.db, &pc("req-sm-a2"), &a.device_code)
            .await
            .expect("poll"),
        Poll::Pending
    ));
    // A second poll within 5 seconds is slow_down.
    assert!(matches!(
        poll(&t.db, &pc("req-sm-a3"), &a.device_code)
            .await
            .expect("poll"),
        Poll::SlowDown
    ));
    forget_poll(&mut su).await;
    let decided = approve(&t, alice, &a, "req-sm-a4").await;
    assert!(!decided.ip_mismatch);
    assert_eq!(state_of(&mut su, a.authorization_id).await, "approved");
    assert!(matches!(
        poll(&t.db, &pc("req-sm-a5"), &a.device_code)
            .await
            .expect("poll"),
        Poll::Connected(_)
    ));
    assert_eq!(state_of(&mut su, a.authorization_id).await, "consumed");
    // A consumed (or any answered) code cannot be decided again.
    let err = decide(
        &t.db,
        &person(alice, "req-sm-a6", PC_IP),
        alice,
        &a.user_code,
        Decision::Deny,
    )
    .await
    .expect_err("answered");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "unknown_user_code");

    // pending -> denied, final.
    let b = started(&t, "req-sm-b1").await;
    let decided = decide(
        &t.db,
        &person(alice, "req-sm-b2", BROWSER_IP),
        alice,
        &b.user_code,
        Decision::Deny,
    )
    .await
    .expect("deny");
    assert!(decided.ip_mismatch, "the browser is elsewhere");
    assert_eq!(state_of(&mut su, b.authorization_id).await, "denied");
    assert!(matches!(
        poll(&t.db, &pc("req-sm-b3"), &b.device_code)
            .await
            .expect("poll"),
        Poll::Denied
    ));
    let err = decide(
        &t.db,
        &person(alice, "req-sm-b4", PC_IP),
        alice,
        &b.user_code,
        Decision::Approve,
    )
    .await
    .expect_err("denied is final");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "unknown_user_code");

    // pending -> expired (a row started 11 minutes ago).
    let code = device_code::generate_device_code().expect("rng");
    let hex: String = code.sha256().iter().map(|b| format!("{b:02x}")).collect();
    su_ok(
        &mut su,
        ("device_authorization", 9001),
        &format!(
            "INSERT INTO forge.device_authorizations (id, kind, device_code_hash, user_code, client_name, \
             created_at, expires_at, created_request_id) OVERRIDING SYSTEM VALUE VALUES \
             (9001, 'device_code', '\\x{hex}', 'BBBBBBBB', 'old-pc', now() - interval '11 minutes', \
             now() - interval '1 minute', 'req-sm-c0')"
        ),
    )
    .await;
    assert!(matches!(
        poll(&t.db, &pc("req-sm-c1"), &code).await.expect("poll"),
        Poll::Expired
    ));
    assert_eq!(state_of(&mut su, 9001).await, "expired");
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM forge.audit_log WHERE request_id = 'req-sm-c1' ORDER BY id",
    )
    .fetch_all(&mut su)
    .await
    .expect("audit");
    assert_eq!(actions, vec!["device_authorization.expired".to_owned()]);

    // The guard refuses every other move, and a row that starts elsewhere.
    let refused = [
        (a.authorization_id, "pending"),
        (a.authorization_id, "approved"),
        (b.authorization_id, "approved"),
        (b.authorization_id, "pending"),
        (9001, "pending"),
        (9001, "approved"),
    ];
    for (id, to) in refused {
        assert_eq!(
            su_try(
                &mut su,
                ("device_authorization", id),
                &format!("UPDATE forge.device_authorizations SET state = '{to}' WHERE id = {id}"),
            )
            .await
            .as_deref(),
            Some("XF001"),
            "{id} -> {to}"
        );
    }
    let p = started(&t, "req-sm-d1").await;
    assert_eq!(
        su_try(
            &mut su,
            ("device_authorization", p.authorization_id),
            &format!(
                "UPDATE forge.device_authorizations SET state = 'consumed' WHERE id = {}",
                p.authorization_id
            ),
        )
        .await
        .as_deref(),
        Some("XF001"),
        "pending -> consumed skips the approval"
    );
    assert_eq!(
        su_try(
            &mut su,
            ("device_authorization", 9002),
            "INSERT INTO forge.device_authorizations (id, kind, device_code_hash, user_code, client_name, \
             expires_at, created_request_id, state) OVERRIDING SYSTEM VALUE VALUES \
             (9002, 'device_code', sha256('x'), 'CCCCCCCC', 'pc', now() + interval '5 minutes', 'r', 'approved')",
        )
        .await
        .as_deref(),
        Some("XF001"),
        "an authorization starts pending"
    );
    t.drop_now().await;
}

#[tokio::test]
async fn device_code_is_stored_hashed_and_single_use() {
    let t = FreshDb::migrated().await;
    let alice = human(&t, "alice").await;
    let s = started(&t, "req-hash-1").await;
    let shown = s.device_code.reveal();
    let mut su = t.superuser().await;
    let (stored, whole_row, user_code, ip): (Vec<u8>, String, String, Option<String>) =
        sqlx::query_as(
            "SELECT device_code_hash, row_to_json(d)::text, user_code, host(requested_ip) \
             FROM forge.device_authorizations d WHERE id = $1",
        )
        .bind(s.authorization_id)
        .fetch_one(&mut su)
        .await
        .expect("row");
    assert_eq!(stored, s.device_code.sha256().to_vec());
    assert!(
        !whole_row.contains(&shown[4..]),
        "the code itself is never stored"
    );
    assert_eq!(user_code, s.user_code.as_str());
    assert_eq!(ip.as_deref(), Some("192.0.2.3"));
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT action FROM forge.audit_log WHERE request_id = 'req-hash-1'"
        )
        .fetch_one(&mut su)
        .await
        .expect("audit"),
        "device_authorization.started"
    );
    // The read pool sees neither the hash nor the user code.
    for column in ["device_code_hash", "user_code"] {
        let visible: bool = sqlx::query_scalar(
            "SELECT has_column_privilege('forge_ro', 'forge.device_authorizations', $1, 'SELECT')",
        )
        .bind(column)
        .fetch_one(&mut su)
        .await
        .expect("privilege");
        assert!(!visible, "{column}");
    }

    let pending_row = pending(&t.db, &s.user_code)
        .await
        .expect("pending")
        .expect("shown to the approver");
    assert_eq!(pending_row.client_name, "build-pc-01");
    assert_eq!(pending_row.requested_ip.as_deref(), Some("192.0.2.3"));
    approve(&t, alice, &s, "req-hash-2").await;
    let parsed = device_code::parse_device_code(&shown).expect("parse");
    let connected = match poll(&t.db, &pc("req-hash-3"), &parsed).await.expect("poll") {
        Poll::Connected(c) => c,
        other @ (Poll::Pending | Poll::SlowDown | Poll::Denied | Poll::Expired) => {
            panic!("expected the tokens, got {other:?}")
        }
    };
    let personal = authenticate(
        &t.db,
        &rid("req-hash-4"),
        &connected.personal.token.reveal(),
    )
    .await
    .expect("personal token works");
    assert!(!personal.is_agent);
    assert_eq!(personal.scopes, DEVICE_SCOPES.to_vec());
    let agent = authenticate(&t.db, &rid("req-hash-5"), &connected.agent.token.reveal())
        .await
        .expect("agent token works");
    assert!(agent.is_agent);
    assert_eq!(agent.scopes, DEVICE_SCOPES.to_vec());
    let rows: Vec<(Option<i64>, String, bool)> = sqlx::query_as(
        "SELECT device_id, name, expires_at BETWEEN now() + interval '89 days' \
         AND now() + interval '91 days' FROM forge.tokens ORDER BY id",
    )
    .fetch_all(&mut su)
    .await
    .expect("tokens");
    assert_eq!(
        rows,
        vec![
            (
                Some(connected.device_id),
                "gstn: build-pc-01".to_owned(),
                true
            ),
            (
                Some(connected.device_id),
                "Claude Code: build-pc-01".to_owned(),
                true
            ),
        ]
    );
    let actions: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT action, actor_kind, resource_type FROM forge.audit_log \
         WHERE request_id = 'req-hash-3' ORDER BY id",
    )
    .fetch_all(&mut su)
    .await
    .expect("audit");
    assert_eq!(
        actions,
        vec![
            (
                "device_authorization.consumed".into(),
                "user".into(),
                "device_authorization".into()
            ),
            ("device.created".into(), "user".into(), "user".into()),
            ("token.created".into(), "user".into(), "user".into()),
            ("token.created".into(), "user".into(), "user".into()),
        ]
    );

    // Single use: the same code again, after the poll interval.
    forget_poll(&mut su).await;
    let err = poll(&t.db, &pc("req-hash-6"), &parsed)
        .await
        .expect_err("handed out once");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "consumed");
    let tokens: i64 = sqlx::query_scalar("SELECT count(*) FROM forge.tokens")
        .fetch_one(&mut su)
        .await
        .expect("count");
    assert_eq!(tokens, 2);
    let unknown = device_code::generate_device_code().expect("rng");
    let err = poll(&t.db, &pc("req-hash-7"), &unknown)
        .await
        .expect_err("unknown");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "unknown");
    // A token cannot approve (the backstop under authorize()).
    let other = started(&t, "req-hash-8").await;
    let mut by_token = person(alice, "req-hash-9", PC_IP);
    by_token.credential_id = Some(connected.personal.token_id);
    let err = decide(&t.db, &by_token, alice, &other.user_code, Decision::Approve)
        .await
        .expect_err("session only");
    assert_reason(&err, ErrorCode::InsufficientScope, "session_required");
    t.drop_now().await;
}

#[tokio::test]
async fn rotation_keeps_scopes_and_is_agent_and_device() {
    let t = FreshDb::migrated().await;
    let alice = human(&t, "alice").await;
    let c = connect(&t, alice, "rot").await;
    let old = c.agent.token_id;
    let mut ctx = person(alice, "req-rot-1", PC_IP);
    ctx.credential_id = Some(old);
    let err = rotate(&t.db, &ctx, old, alice)
        .await
        .expect_err("90 days left");
    assert_reason(&err, ErrorCode::DeviceTokenRotationRefused, "too_early");

    let mut su = t.superuser().await;
    expire_in(&mut su, alice, old, 10).await;
    let new = rotate(&t.db, &ctx, old, alice).await.expect("rotate");
    type Row = (
        i64,
        Option<i64>,
        String,
        Vec<String>,
        bool,
        Option<i64>,
        bool,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, device_id, name, scopes, is_agent, replaces_token_id, \
             expires_at > now() + interval '89 days' FROM forge.tokens WHERE id IN ($1, $2) \
             ORDER BY id",
    )
    .bind(old)
    .bind(new.token_id)
    .fetch_all(&mut su)
    .await
    .expect("rows");
    let (o, n) = (&rows[0], &rows[1]);
    assert_eq!(n.1, o.1, "same device");
    assert_eq!(n.1, Some(c.device_id));
    assert_eq!(n.2, o.2, "same name");
    assert_eq!(n.3, o.3, "same scopes");
    assert!(n.4 && o.4, "still an agent token");
    assert_eq!(n.5, Some(old));
    assert!(n.6, "a fresh 90 days");
    assert_eq!(
        audit_actions(&mut su, "req-rot-1").await,
        vec!["token.rotated".to_owned()]
    );
    // An ordinary token is never renewed by itself.
    let plain = crate::tokens::issue(
        &t.db,
        &system("req-rot-2"),
        &NewToken {
            user: alice,
            name: "ci".to_owned(),
            scopes: vec![Scope::ReadApi],
            expires_in: None,
            is_agent: false,
        },
    )
    .await
    .expect("issue");
    let err = rotate(&t.db, &system("req-rot-3"), plain.token_id, alice)
        .await
        .expect_err("not a device token");
    assert_reason(
        &err,
        ErrorCode::DeviceTokenRotationRefused,
        "not_device_bound",
    );
    // The table refuses a replacement that widens the scopes.
    let refused = su_try(
        &mut su,
        ("user", alice.get()),
        &format!(
            "INSERT INTO forge.tokens (user_id, public_id, secret_sha256, name, scopes, expires_at, \
             is_agent, device_id, replaces_token_id) VALUES ({}, 'ffffffffffffffff', sha256('w'), \
             'gstn: build-pc-01', ARRAY['read_repository','write_repository','api','admin'], \
             now() + interval '1 day', false, {}, {})",
            alice.get(),
            c.device_id,
            c.personal.token_id
        ),
    )
    .await;
    assert_eq!(refused.as_deref(), Some("23514"));
    t.drop_now().await;
}

async fn audit_actions(su: &mut PgConnection, request: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT action FROM forge.audit_log WHERE request_id = $1 ORDER BY id")
        .bind(request)
        .fetch_all(su)
        .await
        .expect("audit")
}

#[tokio::test]
async fn old_token_is_revoked_when_new_token_is_first_used() {
    let t = FreshDb::migrated().await;
    let alice = human(&t, "alice").await;
    let c = connect(&t, alice, "use").await;
    let mut su = t.superuser().await;
    let old = c.personal.token_id;
    expire_in(&mut su, alice, old, 3).await;
    let mut ctx = person(alice, "req-use-1", PC_IP);
    ctx.credential_id = Some(old);
    let new = rotate(&t.db, &ctx, old, alice).await.expect("rotate");
    // Until the replacement is used, the old token still works.
    authenticate(&t.db, &rid("req-use-2"), &c.personal.token.reveal())
        .await
        .expect("old still valid");
    assert_eq!(revoked_reason(&mut su, old).await, None);
    authenticate(&t.db, &rid("req-use-3"), &new.token.reveal())
        .await
        .expect("new works");
    assert_eq!(
        revoked_reason(&mut su, old).await.as_deref(),
        Some("rotated")
    );
    assert_eq!(
        audit_actions(&mut su, "req-use-3").await,
        vec!["token.revoked".to_owned()]
    );
    // A second use changes nothing.
    authenticate(&t.db, &rid("req-use-5"), &new.token.reveal())
        .await
        .expect("still works");
    assert!(audit_actions(&mut su, "req-use-5").await.is_empty());

    // Unused for 24 hours: the sweep retires the replaced token.
    let agent_old = c.agent.token_id;
    expire_in(&mut su, alice, agent_old, 3).await;
    let mut ctx = person(alice, "req-use-6", PC_IP);
    ctx.credential_id = Some(agent_old);
    let agent_new = rotate(&t.db, &ctx, agent_old, alice).await.expect("rotate");
    assert_eq!(
        sweep_replaced(&t.db, &system("req-use-7"), 10)
            .await
            .expect("sweep")
            .done,
        0,
        "not yet 24 hours"
    );
    su_ok(
        &mut su,
        ("user", alice.get()),
        &format!(
            "UPDATE forge.tokens SET created_at = now() - interval '25 hours' WHERE id = {}",
            agent_new.token_id
        ),
    )
    .await;
    let swept = sweep_replaced(&t.db, &system("req-use-8"), 10)
        .await
        .expect("sweep");
    assert_eq!(swept.done, 1);
    assert!(swept.failed.is_empty(), "{:?}", swept.failed);
    // The old token was retired by the sweep (its replacement unused):
    // presenting it again is an ordinary revoked token, not a reuse.
    let err = authenticate(&t.db, &rid("req-use-8b"), &c.agent.token.reveal())
        .await
        .expect_err("retired");
    assert_reason(&err, ErrorCode::Unauthenticated, "revoked");
    assert_eq!(
        revoked_reason(&mut su, agent_old).await.as_deref(),
        Some("rotated")
    );
    authenticate(&t.db, &rid("req-use-9"), &agent_new.token.reveal())
        .await
        .expect("the replacement works");
    t.drop_now().await;
}

#[tokio::test]
async fn revoking_device_revokes_its_tokens() {
    let t = FreshDb::migrated().await;
    let alice = human(&t, "alice").await;
    let c = connect(&t, alice, "rev").await;
    let other = connect(&t, alice, "keep").await;
    authenticate(&t.db, &rid("req-rev-0"), &c.agent.token.reveal())
        .await
        .expect("used once: the device is seen");
    let listed = list(&t.db, alice).await.expect("list");
    assert_eq!(listed.len(), 2);
    let seen = listed
        .iter()
        .find(|d| d.device_id == c.device_id)
        .expect("listed");
    assert!(seen.last_seen_at.is_some());
    assert_eq!(seen.active_tokens, 2);
    assert_eq!(owner(&t.db, c.device_id).await.expect("owner"), Some(alice));
    assert_eq!(
        device_of_token(&t.db, c.agent.token_id).await.expect("of"),
        Some((c.device_id, alice))
    );

    let outcome = revoke(&t.db, &person(alice, "req-rev-1", PC_IP), c.device_id)
        .await
        .expect("revoke");
    assert_eq!(outcome, RevokeOutcome::Revoked { tokens: 2 });
    let mut su = t.superuser().await;
    assert_eq!(
        audit_actions(&mut su, "req-rev-1").await,
        vec![
            "device.revoked".to_owned(),
            "token.revoked".to_owned(),
            "token.revoked".to_owned()
        ]
    );
    let events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM forge.events WHERE event_type = 'token.revoked'")
            .fetch_one(&mut su)
            .await
            .expect("events");
    assert_eq!(events, 2);
    for token in [&c.personal, &c.agent] {
        assert_eq!(
            revoked_reason(&mut su, token.token_id).await.as_deref(),
            Some("device_revoked")
        );
        let err = authenticate(&t.db, &rid("req-rev-2"), &token.token.reveal())
            .await
            .expect_err("revoked");
        assert_reason(&err, ErrorCode::Unauthenticated, "revoked");
    }
    // The other PC is untouched.
    authenticate(&t.db, &rid("req-rev-3"), &other.personal.token.reveal())
        .await
        .expect("other PC");
    let listed = list(&t.db, alice).await.expect("list");
    let gone = listed
        .iter()
        .find(|d| d.device_id == c.device_id)
        .expect("still listed");
    assert!(gone.revoked_at.is_some());
    assert_eq!(gone.active_tokens, 0);
    assert_eq!(
        revoke(&t.db, &person(alice, "req-rev-4", PC_IP), c.device_id)
            .await
            .expect("again"),
        RevokeOutcome::AlreadyRevoked
    );
    // A revoked device gets no new token, and is never un-revoked.
    let err = rotate(&t.db, &system("req-rev-5"), c.agent.token_id, alice)
        .await
        .expect_err("device revoked");
    assert_reason(
        &err,
        ErrorCode::DeviceTokenRotationRefused,
        "device_revoked",
    );
    assert_eq!(
        su_try(
            &mut su,
            ("user", alice.get()),
            &format!(
                "UPDATE forge.devices SET revoked_at = NULL WHERE id = {}",
                c.device_id
            ),
        )
        .await
        .as_deref(),
        Some("XF001")
    );
    assert_eq!(
        su_try(
            &mut su,
            ("user", alice.get()),
            &format!(
                "INSERT INTO forge.tokens (user_id, public_id, secret_sha256, name, scopes, \
                 expires_at, device_id) VALUES ({}, 'eeeeeeeeeeeeeeee', sha256('z'), 'x', \
                 ARRAY['api'], now() + interval '1 day', {})",
                alice.get(),
                c.device_id
            ),
        )
        .await
        .as_deref(),
        Some("23514")
    );
    let err = revoke(&t.db, &system("req-rev-6"), 999_999)
        .await
        .expect_err("absent");
    assert_reason(&err, ErrorCode::NotFound, "absent");
    t.drop_now().await;
}

/// `n` active tokens for `user`, inserted directly, with their audit row.
async fn seed_active(su: &mut PgConnection, user: UserId, n: i64) {
    su_ok(
        su,
        ("user", user.get()),
        &format!(
            "INSERT INTO forge.tokens (user_id, public_id, secret_sha256, name, scopes, expires_at) \
             SELECT {}, lpad(to_hex(i), 16, '0'), sha256(i::text::bytea), 'seed', \
             ARRAY['read_api'], now() + interval '30 days' FROM generate_series(1, {n}) AS i",
            user.get()
        ),
    )
    .await;
}

#[tokio::test]
async fn active_token_limit_counts_device_tokens() {
    let t = FreshDb::migrated().await;
    let alice = human(&t, "alice").await;
    let mut su = t.superuser().await;
    // 49 active: one PC needs two free slots.
    seed_active(&mut su, alice, MAX_ACTIVE_TOKENS - 1).await;
    let s = started(&t, "req-lim-1").await;
    approve(&t, alice, &s, "req-lim-2").await;
    let err = poll(&t.db, &pc("req-lim-3"), &s.device_code)
        .await
        .expect_err("no room for two tokens");
    assert_reason(&err, ErrorCode::TokenRequestInvalid, "active_limit");
    assert_eq!(state_of(&mut su, s.authorization_id).await, "approved");
    let devices: i64 = sqlx::query_scalar("SELECT count(*) FROM forge.devices")
        .fetch_one(&mut su)
        .await
        .expect("devices");
    assert_eq!(devices, 0, "nothing written");

    // One freed slot later (48 active), the same approval connects: 50.
    su_ok(
        &mut su,
        ("user", alice.get()),
        "UPDATE forge.tokens SET revoked_at = now(), revoked_reason = 'revoked' \
         WHERE id = (SELECT min(id) FROM forge.tokens)",
    )
    .await;
    forget_poll(&mut su).await;
    let c = match poll(&t.db, &pc("req-lim-4"), &s.device_code)
        .await
        .expect("poll")
    {
        Poll::Connected(c) => c,
        other @ (Poll::Pending | Poll::SlowDown | Poll::Denied | Poll::Expired) => {
            panic!("expected the tokens, got {other:?}")
        }
    };
    // Device tokens count against an ordinary issue.
    let err = crate::tokens::issue(
        &t.db,
        &system("req-lim-5"),
        &NewToken {
            user: alice,
            name: "ci".to_owned(),
            scopes: vec![Scope::ReadApi],
            expires_in: None,
            is_agent: false,
        },
    )
    .await
    .expect_err("50 active, device tokens included");
    assert_reason(&err, ErrorCode::TokenRequestInvalid, "active_limit");
    // A rotation is not refused at the limit (ADR-0044 §5).
    expire_in(&mut su, alice, c.agent.token_id, 5).await;
    let mut ctx = person(alice, "req-lim-6", PC_IP);
    ctx.credential_id = Some(c.agent.token_id);
    rotate(&t.db, &ctx, c.agent.token_id, alice)
        .await
        .expect("rotation at the limit");
    t.drop_now().await;
}

// RFC 7636 Appendix B.
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

fn loopback_request(port: u16) -> LoopbackRequest {
    LoopbackRequest {
        client_name: "laptop-07".to_owned(),
        code_challenge: CHALLENGE.to_owned(),
        redirect_host: LoopbackHost::V4,
        redirect_port: port,
    }
}

#[tokio::test]
async fn loopback_code_is_single_use_and_bound_to_pkce_and_port() {
    let t = FreshDb::migrated().await;
    let alice = human(&t, "alice").await;
    let mut su = t.superuser().await;
    // A token never approves; bad shapes are refused before anything is written.
    let mut by_token = person(alice, "req-lb-0", PC_IP);
    by_token.credential_id = Some(1);
    let err = approve_loopback(&t.db, &by_token, alice, &loopback_request(53_682))
        .await
        .expect_err("session only");
    assert_reason(&err, ErrorCode::InsufficientScope, "session_required");
    let err = approve_loopback(
        &t.db,
        &person(alice, "req-lb-1", PC_IP),
        alice,
        &loopback_request(80),
    )
    .await
    .expect_err("privileged port");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "redirect_port");
    let mut bad = loopback_request(53_682);
    bad.code_challenge = "plain".to_owned();
    let err = approve_loopback(&t.db, &person(alice, "req-lb-2", PC_IP), alice, &bad)
        .await
        .expect_err("not S256");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "code_challenge");

    let approved = approve_loopback(
        &t.db,
        &person(alice, "req-lb-3", PC_IP),
        alice,
        &loopback_request(53_682),
    )
    .await
    .expect("approve");
    assert_eq!(
        state_of(&mut su, approved.authorization_id).await,
        "approved"
    );
    assert_eq!(
        audit_actions(&mut su, "req-lb-3").await,
        vec!["device_authorization.approved".to_owned()]
    );
    let (stored, whole_row): (Vec<u8>, String) = sqlx::query_as(
        "SELECT auth_code_hash, row_to_json(d)::text FROM forge.device_authorizations d \
         WHERE id = $1",
    )
    .bind(approved.authorization_id)
    .fetch_one(&mut su)
    .await
    .expect("row");
    let shown = approved.code.reveal();
    assert_eq!(stored, approved.code.sha256().to_vec());
    assert!(
        !whole_row.contains(&shown[4..]),
        "the code itself is never stored"
    );
    let url = device_code::loopback_redirect(
        approved.redirect_host,
        approved.redirect_port,
        &approved.code,
        "st-1",
    )
    .expect("redirect");
    assert!(url.starts_with("http://127.0.0.1:53682/callback?code=fga_"));

    // Wrong verifier, wrong port: refused, nothing consumed.
    let code = device_code::parse_auth_code(&shown).expect("parse");
    let wrong = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXK";
    let err = exchange(
        &t.db,
        &pc("req-lb-4"),
        &code,
        wrong,
        LoopbackHost::V4,
        53_682,
    )
    .await
    .expect_err("pkce");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "pkce_mismatch");
    let err = exchange(
        &t.db,
        &pc("req-lb-5"),
        &code,
        VERIFIER,
        LoopbackHost::V4,
        53_683,
    )
    .await
    .expect_err("port");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "redirect_mismatch");
    assert_eq!(
        state_of(&mut su, approved.authorization_id).await,
        "approved"
    );

    let connected = exchange(
        &t.db,
        &pc("req-lb-6"),
        &code,
        VERIFIER,
        LoopbackHost::V4,
        53_682,
    )
    .await
    .expect("exchange");
    assert_eq!(
        state_of(&mut su, approved.authorization_id).await,
        "consumed"
    );
    let agent = authenticate(&t.db, &rid("req-lb-7"), &connected.agent.token.reveal())
        .await
        .expect("agent token");
    assert!(agent.is_agent);
    assert_eq!(
        audit_actions(&mut su, "req-lb-6").await,
        vec![
            "device_authorization.consumed".to_owned(),
            "device.created".to_owned(),
            "token.created".to_owned(),
            "token.created".to_owned()
        ]
    );
    let err = exchange(
        &t.db,
        &pc("req-lb-8"),
        &code,
        VERIFIER,
        LoopbackHost::V4,
        53_682,
    )
    .await
    .expect_err("once");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "consumed");

    // A code past its 5 minutes is expired, never exchanged.
    let late = approve_loopback(
        &t.db,
        &person(alice, "req-lb-9", PC_IP),
        alice,
        &loopback_request(53_690),
    )
    .await
    .expect("approve");
    age(&mut su, late.authorization_id, 6).await;
    let err = exchange(
        &t.db,
        &pc("req-lb-10"),
        &late.code,
        VERIFIER,
        LoopbackHost::V4,
        53_690,
    )
    .await
    .expect_err("expired");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "expired");
    assert_eq!(state_of(&mut su, late.authorization_id).await, "expired");
    // The kinds keep their own fields.
    assert_eq!(
        su_try(
            &mut su,
            ("device_authorization", 9003),
            "INSERT INTO forge.device_authorizations (id, kind, auth_code_hash, code_challenge, \
             redirect_host, redirect_port, client_name, expires_at, created_request_id) \
             OVERRIDING SYSTEM VALUE VALUES (9003, 'loopback', sha256('y'), \
             'E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM', 'evil.example', 5000, 'pc', \
             now() + interval '1 minute', 'r')",
        )
        .await
        .as_deref(),
        Some("23514"),
        "only a loopback host"
    );
    t.drop_now().await;
}

/// Move an authorization `minutes` into the past (its lifetime CHECK keeps
/// created_at and expires_at together; the guard would refuse the edit).
async fn age(su: &mut PgConnection, id: i64, minutes: i64) {
    sqlx::raw_sql(&format!(
        "ALTER TABLE forge.device_authorizations DISABLE TRIGGER device_authorizations_forward; \
         ALTER TABLE forge.device_authorizations DISABLE TRIGGER audited_change_present; \
         UPDATE forge.device_authorizations SET created_at = created_at - interval '{minutes} minutes', \
         expires_at = expires_at - interval '{minutes} minutes' WHERE id = {id}; \
         ALTER TABLE forge.device_authorizations ENABLE ALWAYS TRIGGER audited_change_present; \
         ALTER TABLE forge.device_authorizations ENABLE ALWAYS TRIGGER device_authorizations_forward"
    ))
    .execute(su)
    .await
    .expect("age the authorization");
}

async fn device_revoked(su: &mut PgConnection, device_id: i64) -> bool {
    sqlx::query_scalar("SELECT revoked_at IS NOT NULL FROM forge.devices WHERE id = $1")
        .bind(device_id)
        .fetch_one(su)
        .await
        .expect("device")
}

#[tokio::test]
async fn rotation_refuses_a_caller_who_does_not_own_the_token() {
    let t = FreshDb::migrated().await;
    let alice = human(&t, "alice").await;
    let bob = human(&t, "bob").await;
    let c = connect(&t, alice, "own").await;
    let mut su = t.superuser().await;
    expire_in(&mut su, alice, c.personal.token_id, 3).await;
    let mut ctx = person(bob, "req-own-1", PC_IP);
    ctx.credential_id = Some(c.personal.token_id);
    let err = rotate(&t.db, &ctx, c.personal.token_id, bob)
        .await
        .expect_err("not bob's token");
    assert_reason(
        &err,
        ErrorCode::DeviceTokenRotationRefused,
        "owner_mismatch",
    );
    let replacements: i64 =
        sqlx::query_scalar("SELECT count(*) FROM forge.tokens WHERE replaces_token_id IS NOT NULL")
            .fetch_one(&mut su)
            .await
            .expect("count");
    assert_eq!(replacements, 0, "nothing written");
    assert!(audit_actions(&mut su, "req-own-1").await.is_empty());
    t.drop_now().await;
}

#[tokio::test]
async fn reusing_a_replaced_token_revokes_the_whole_device() {
    let t = FreshDb::migrated().await;
    let alice = human(&t, "alice").await;
    let mut su = t.superuser().await;

    // 1. A replaced token presented for rotation again. While the
    // replacement is unused (the PC may have lost the answer): refused,
    // nothing revoked.
    let c = connect(&t, alice, "reuse1").await;
    let old = c.agent.token_id;
    expire_in(&mut su, alice, old, 3).await;
    let mut ctx = person(alice, "req-reuse-1", PC_IP);
    ctx.credential_id = Some(old);
    let new = rotate(&t.db, &ctx, old, alice).await.expect("rotate");
    let mut retry = person(alice, "req-reuse-1b", PC_IP);
    retry.credential_id = Some(old);
    let err = rotate(&t.db, &retry, old, alice)
        .await
        .expect_err("replaced once");
    assert_reason(
        &err,
        ErrorCode::DeviceTokenRotationRefused,
        "already_replaced",
    );
    assert!(!device_revoked(&mut su, c.device_id).await);
    authenticate(&t.db, &rid("req-reuse-1c"), &c.agent.token.reveal())
        .await
        .expect("the old token still works until the replacement is used");
    // Once the replacement is in use, rotating the old one is a reuse.
    authenticate(&t.db, &rid("req-reuse-1d"), &new.token.reveal())
        .await
        .expect("replacement used");
    let mut again = person(alice, "req-reuse-2", PC_IP);
    again.credential_id = Some(old);
    let err = rotate(&t.db, &again, old, alice)
        .await
        .expect_err("rotated after the replacement was used");
    assert_reason(
        &err,
        ErrorCode::DeviceTokenReuseDetected,
        "replaced_token_rotated",
    );
    assert!(device_revoked(&mut su, c.device_id).await);
    // The old token was retired by the replacement's first use already.
    assert_eq!(
        revoked_reason(&mut su, old).await.as_deref(),
        Some("rotated")
    );
    for token in [new.token_id, c.personal.token_id] {
        assert_eq!(
            revoked_reason(&mut su, token).await.as_deref(),
            Some("device_revoked"),
            "{token}"
        );
    }
    let (actor, reason, ip): (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT actor_kind, details->>'reason', host(source_ip) FROM forge.audit_log WHERE request_id = 'req-reuse-2' AND action = 'device.revoked'",
    )
    .fetch_one(&mut su)
    .await
    .expect("audited");
    assert_eq!(actor, "system");
    assert_eq!(reason.as_deref(), Some("token_reuse"));
    assert_eq!(ip.as_deref(), Some("192.0.2.3"), "the request's address");

    // 2. The old token used after its replacement was used.
    let d = connect(&t, alice, "reuse2").await;
    let old = d.personal.token_id;
    expire_in(&mut su, alice, old, 3).await;
    let mut ctx = person(alice, "req-reuse-3", PC_IP);
    ctx.credential_id = Some(old);
    let new = rotate(&t.db, &ctx, old, alice).await.expect("rotate");
    authenticate(&t.db, &rid("req-reuse-4"), &new.token.reveal())
        .await
        .expect("the replacement's first use retires the old one");
    // Within the grace after the replacement's first use (requests in
    // flight from the same PC): an ordinary revoked token, the PC stays.
    let err = authenticate(&t.db, &rid("req-reuse-4b"), &d.personal.token.reveal())
        .await
        .expect_err("retired");
    assert_reason(&err, ErrorCode::Unauthenticated, "revoked");
    assert!(!device_revoked(&mut su, d.device_id).await);
    su_ok(
        &mut su,
        ("user", alice.get()),
        &format!(
            "UPDATE forge.tokens SET revoked_at = revoked_at - interval '61 seconds' WHERE id = {old}"
        ),
    )
    .await;
    let err = crate::tokens::authenticate_from(
        &t.db,
        &rid("req-reuse-5"),
        &d.personal.token.reveal(),
        Some(BROWSER_IP),
    )
    .await
    .expect_err("rotated-out token used after the grace");
    assert_reason(
        &err,
        ErrorCode::DeviceTokenReuseDetected,
        "rotated_token_used",
    );
    assert!(device_revoked(&mut su, d.device_id).await);
    let ip: Option<String> = sqlx::query_scalar(
        "SELECT host(source_ip) FROM forge.audit_log WHERE request_id = 'req-reuse-5' AND action = 'device.revoked'",
    )
    .fetch_one(&mut su)
    .await
    .expect("audited");
    assert_eq!(ip.as_deref(), Some("192.0.2.4"), "the presenter's address");
    let err = authenticate(&t.db, &rid("req-reuse-6"), &new.token.reveal())
        .await
        .expect_err("the replacement went with the device");
    assert_reason(&err, ErrorCode::Unauthenticated, "revoked");
    t.drop_now().await;
}

#[tokio::test]
async fn concurrent_polls_get_one_answer_and_slow_down_for_the_rest() {
    let t = FreshDb::migrated().await;
    let s = started(&t, "req-race-0").await;
    for round in 0..5 {
        let mut su = t.superuser().await;
        forget_poll(&mut su).await;
        let ctxs: Vec<ChangeContext> = ["a", "b", "c", "d"]
            .iter()
            .map(|x| pc(&format!("req-race-{round}-{x}")))
            .collect();
        let (a, b, c, d) = tokio::join!(
            poll(&t.db, &ctxs[0], &s.device_code),
            poll(&t.db, &ctxs[1], &s.device_code),
            poll(&t.db, &ctxs[2], &s.device_code),
            poll(&t.db, &ctxs[3], &s.device_code),
        );
        let answers: Vec<Poll> = [a, b, c, d].into_iter().map(|r| r.expect("poll")).collect();
        let pending = answers
            .iter()
            .filter(|p| matches!(p, Poll::Pending))
            .count();
        let slow = answers
            .iter()
            .filter(|p| matches!(p, Poll::SlowDown))
            .count();
        assert_eq!((pending, slow), (1, 3), "round {round}: {answers:?}");
    }
    t.drop_now().await;
}

#[tokio::test]
async fn loopback_exchange_checks_the_host_and_gives_up_after_three_failures() {
    let t = FreshDb::migrated().await;
    let alice = human(&t, "alice").await;
    let mut su = t.superuser().await;
    let approved = approve_loopback(
        &t.db,
        &person(alice, "req-try-0", PC_IP),
        alice,
        &loopback_request(53_700),
    )
    .await
    .expect("approve");
    let code = approved.code;
    let err = exchange(
        &t.db,
        &pc("req-try-1"),
        &code,
        VERIFIER,
        LoopbackHost::V6,
        53_700,
    )
    .await
    .expect_err("host");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "redirect_mismatch");
    let wrong = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXK";
    let err = exchange(
        &t.db,
        &pc("req-try-2"),
        &code,
        wrong,
        LoopbackHost::V4,
        53_700,
    )
    .await
    .expect_err("pkce");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "pkce_mismatch");
    assert_eq!(
        state_of(&mut su, approved.authorization_id).await,
        "approved"
    );
    let err = exchange(
        &t.db,
        &pc("req-try-3"),
        &code,
        wrong,
        LoopbackHost::V4,
        53_700,
    )
    .await
    .expect_err("third failure");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "too_many_attempts");
    assert_eq!(
        state_of(&mut su, approved.authorization_id).await,
        "expired"
    );
    assert_eq!(
        audit_actions(&mut su, "req-try-3").await,
        vec!["device_authorization.expired".to_owned()]
    );
    // The right verifier no longer helps.
    let err = exchange(
        &t.db,
        &pc("req-try-4"),
        &code,
        VERIFIER,
        LoopbackHost::V4,
        53_700,
    )
    .await
    .expect_err("expired");
    assert_reason(&err, ErrorCode::DeviceCodeInvalid, "expired");
    t.drop_now().await;
}

#[tokio::test]
async fn sweep_expires_stale_authorizations() {
    let t = FreshDb::migrated().await;
    let alice = human(&t, "alice").await;
    let mut su = t.superuser().await;
    let stale = started(&t, "req-sw-1").await;
    let fresh = started(&t, "req-sw-2").await;
    let approved = approve_loopback(
        &t.db,
        &person(alice, "req-sw-3", PC_IP),
        alice,
        &loopback_request(53_710),
    )
    .await
    .expect("approve");
    age(&mut su, stale.authorization_id, 11).await;
    age(&mut su, approved.authorization_id, 6).await;
    let swept = sweep_expired_authorizations(&t.db, &system("req-sw-4"), 10)
        .await
        .expect("sweep");
    assert_eq!(swept.done, 2);
    assert!(swept.failed.is_empty(), "{:?}", swept.failed);
    assert_eq!(state_of(&mut su, stale.authorization_id).await, "expired");
    assert_eq!(
        state_of(&mut su, approved.authorization_id).await,
        "expired"
    );
    assert_eq!(state_of(&mut su, fresh.authorization_id).await, "pending");
    assert_eq!(
        audit_actions(&mut su, "req-sw-4").await,
        vec![
            "device_authorization.expired".to_owned(),
            "device_authorization.expired".to_owned()
        ]
    );
    let again = sweep_expired_authorizations(&t.db, &system("req-sw-5"), 10)
        .await
        .expect("sweep");
    assert_eq!(again.done, 0);
    t.drop_now().await;
}

#[tokio::test]
async fn approval_from_another_address_needs_an_explicit_confirmation() {
    let t = FreshDb::migrated().await;
    let alice = human(&t, "alice").await;
    let mut su = t.superuser().await;
    let s = started(&t, "req-conf-1").await;
    // The browser is elsewhere: a plain approval is refused, nothing written.
    let err = decide(
        &t.db,
        &person(alice, "req-conf-2", BROWSER_IP),
        alice,
        &s.user_code,
        Decision::Approve,
    )
    .await
    .expect_err("needs the second confirmation");
    assert_reason(
        &err,
        ErrorCode::DeviceApprovalNeedsConfirmation,
        "address_mismatch",
    );
    assert_eq!(state_of(&mut su, s.authorization_id).await, "pending");
    assert!(audit_actions(&mut su, "req-conf-2").await.is_empty());
    // Confirmed: approved, the mismatch recorded.
    let decided = decide(
        &t.db,
        &person(alice, "req-conf-3", BROWSER_IP),
        alice,
        &s.user_code,
        Decision::ApproveOtherAddress,
    )
    .await
    .expect("confirmed");
    assert!(decided.ip_mismatch);
    assert_eq!(state_of(&mut su, s.authorization_id).await, "approved");
    let confirmed: Option<bool> = sqlx::query_scalar(
        "SELECT (details->>'other_address_confirmed')::boolean FROM forge.audit_log WHERE request_id = 'req-conf-3'",
    )
    .fetch_one(&mut su)
    .await
    .expect("audit");
    assert_eq!(confirmed, Some(true));
    t.drop_now().await;
}

/// An unknown address on either side (behind a proxy that forwarded
/// nothing usable) is never taken as "the same place": a plain approval
/// needs the second confirmation too (plan 24 P2 review).
#[tokio::test]
async fn an_unknown_address_always_needs_the_second_confirmation() {
    let t = FreshDb::migrated().await;
    let alice = human(&t, "alice").await;
    let mut su = t.superuser().await;
    // The browser's address is unknown.
    let s = started(&t, "req-unk-1").await;
    let mut browser = person(alice, "req-unk-2", PC_IP);
    browser.source_ip = None;
    let err = decide(&t.db, &browser, alice, &s.user_code, Decision::Approve)
        .await
        .expect_err("unknown browser address");
    assert_reason(
        &err,
        ErrorCode::DeviceApprovalNeedsConfirmation,
        "address_unknown",
    );
    assert_eq!(state_of(&mut su, s.authorization_id).await, "pending");
    // The PC's address is unknown.
    let mut anonymous = pc("req-unk-3");
    anonymous.source_ip = None;
    let u = start(&t.db, &anonymous, "build-pc-02")
        .await
        .expect("start");
    let err = decide(
        &t.db,
        &person(alice, "req-unk-4", PC_IP),
        alice,
        &u.user_code,
        Decision::Approve,
    )
    .await
    .expect_err("unknown PC address");
    assert_reason(
        &err,
        ErrorCode::DeviceApprovalNeedsConfirmation,
        "address_unknown",
    );
    // Confirmed: approved and recorded as unconfirmed-address.
    let decided = decide(
        &t.db,
        &person(alice, "req-unk-5", PC_IP),
        alice,
        &u.user_code,
        Decision::ApproveOtherAddress,
    )
    .await
    .expect("confirmed");
    assert!(decided.ip_mismatch);
    // A denial needs no confirmation.
    let mut browser = person(alice, "req-unk-6", PC_IP);
    browser.source_ip = None;
    decide(&t.db, &browser, alice, &s.user_code, Decision::Deny)
        .await
        .expect("deny");
    t.drop_now().await;
}
