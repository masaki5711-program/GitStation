//! The PFS portal's members before they sign in (ADR-0021 amendment
//! 2026-12-02) against a migrated database: a listed person becomes a
//! searchable user by the sign-in's rules, a later run follows the display
//! name, an employee number links an existing user, every refusal is
//! skipped and counted, a switched-off or vanished person is never
//! touched, and the first sign-in finds the pre-provisioned user.
//! Synthetic people only (`example.test`).

use forge_core::ids::UserId;
use forge_core::RequestId;
use forge_errors::{ErrorCode, ForgeError};

use super::super::{login_decided, LinkAuthSources, LoginOutcome};
use super::*;
use crate::change::Actor;
use crate::test_support::*;
use crate::users::{self, NewUser};

const ISSUER: &str = "http://127.0.0.1:58080/realms/iotpf";

const RULES: LinkPolicy = LinkPolicy {
    auto_link: true,
    rules: LinkRules::EmployeeNumberOnly {
        auth_sources: LinkAuthSources::ALL,
    },
};

fn system(request: &str) -> ChangeContext {
    ChangeContext::new(
        Actor::System,
        RequestId::parse(request).expect("request id"),
    )
}

fn member(sub: &str, staff: Option<&str>, name: &str) -> DirectoryPerson {
    DirectoryPerson {
        subject: sub.to_owned(),
        username: format!("u-{sub}"),
        display_name: name.to_owned(),
        email: Some(format!("{sub}@example.test")),
        staff_id: staff.map(str::to_owned),
        enabled: true,
    }
}

async fn run(t: &FreshDb, people: &[DirectoryPerson]) -> Provisioned {
    provision(&t.db, &system("req-directory"), ISSUER, people, RULES)
        .await
        .expect("provisioned")
        .expect("not busy")
}

async fn scalar(t: &FreshDb, sql: &str) -> i64 {
    let mut su = t.superuser().await;
    sqlx::query_scalar(sql)
        .fetch_one(&mut su)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

async fn person(t: &FreshDb, name: &str, employee: Option<&str>) -> UserId {
    let mut new = NewUser::human(name, name, &format!("{name}@example.test"));
    new.employee_number = employee.map(str::to_owned);
    users::create(&t.db, &system(&format!("req-user-{name}")), &new)
        .await
        .expect("create user")
        .user_id
}

#[tokio::test]
async fn a_listed_person_becomes_a_searchable_user_before_signing_in() {
    let t = FreshDb::migrated().await;
    let done = run(&t, &[member("sub-hana", Some("SYN0101"), "Hana Synthetic")]).await;
    assert_eq!(done.members, 1);
    assert_eq!(done.created, 1, "{done:?}");
    assert_eq!(done.skipped_total(), 0, "{done:?}");
    assert!(done.touched());

    // The member picker finds them (the read pool's search).
    let found = users::search(&t.db, "Hana").await.expect("search");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].username, "syn0101", "named by the employee number");
    assert_eq!(found[0].display_name, "Hana Synthetic");
    // A normal active human, never an administrator, never signed in.
    assert_eq!(
        scalar(
            &t,
            "SELECT count(*) FROM forge.users WHERE username = 'syn0101' AND kind = 'human' \
             AND state = 'active' AND NOT is_admin"
        )
        .await,
        1
    );
    assert_eq!(
        scalar(
            &t,
            "SELECT count(*) FROM forge.user_identities WHERE subject = 'sub-hana' \
             AND last_login_at IS NULL"
        )
        .await,
        1
    );
    let rows = t
        .json_rows(
            "SELECT action, actor_kind, details FROM forge.audit_log \
             WHERE action IN ('user.created', 'user.identity_linked') ORDER BY id",
        )
        .await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows.iter().all(|r| r["actor_kind"] == "system"), "{rows:?}");
    assert_eq!(rows[1]["details"]["via"], "directory");
    assert!(!format!("{rows:?}").contains("sub-hana"), "{rows:?}");

    // The same list again writes nothing.
    let audits = scalar(&t, "SELECT count(*) FROM forge.audit_log").await;
    let again = run(&t, &[member("sub-hana", Some("SYN0101"), "Hana Synthetic")]).await;
    assert_eq!(again.unchanged, 1, "{again:?}");
    assert!(!again.touched());
    assert_eq!(
        scalar(&t, "SELECT count(*) FROM forge.audit_log").await,
        audits
    );
    t.drop_now().await;
}

#[tokio::test]
async fn a_later_run_follows_the_portals_display_name() {
    let t = FreshDb::migrated().await;
    run(&t, &[member("sub-iku", Some("SYN0102"), "Iku Old")]).await;
    let done = run(
        &t,
        &[member("sub-iku", Some("SYN0102"), "  Iku New\u{7}  ")],
    )
    .await;
    assert_eq!(done.renamed, 1, "{done:?}");
    let found = users::search(&t.db, "syn0102").await.expect("search");
    assert_eq!(found[0].display_name, "Iku New");
    let rows = t
        .json_rows("SELECT details FROM forge.audit_log WHERE action = 'user.display_name_synced'")
        .await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["details"]["source"], "directory");
    assert!(
        !format!("{rows:?}").contains("Iku"),
        "the name is not audited"
    );
    // An empty name from the portal never blanks the account.
    let blank = run(&t, &[member("sub-iku", Some("SYN0102"), "   ")]).await;
    assert_eq!(blank.unchanged, 1, "{blank:?}");
    t.drop_now().await;
}

#[tokio::test]
async fn an_existing_user_is_never_linked_by_the_unsigned_list() {
    let t = FreshDb::migrated().await;
    // The directory's employee number is unsigned: a user who already has
    // it links at their own first sign-in, never here.
    let jun = person(&t, "jun", Some("syn0103")).await;
    // The same e-mail as an existing user never links either (a new user
    // would need that e-mail: refused).
    let kei = person(&t, "kei", None).await;
    let mut by_mail = member("sub-kei", Some("SYN0104"), "Kei");
    by_mail.email = Some("kei@example.test".to_owned());
    let done = run(&t, &[member("sub-jun", Some("SYN0103"), "Jun"), by_mail]).await;
    assert_eq!(done.linked, 0, "{done:?}");
    assert_eq!(
        done.skipped.get("existing_user_signs_in_first"),
        Some(&1),
        "{done:?}"
    );
    assert_eq!(done.skipped.get("email_taken"), Some(&1), "{done:?}");
    for user in [jun, kei] {
        assert_eq!(
            scalar(
                &t,
                &format!(
                    "SELECT count(*) FROM forge.user_identities WHERE user_id = {}",
                    user.get()
                )
            )
            .await,
            0
        );
    }
    // Jun's own sign-in (a verified token) still links them as before.
    let who = LoginIdentity {
        issuer: ISSUER,
        subject: "sub-jun",
        employee_number: Some("SYN0103"),
        email: Some("jun@example.test"),
        email_verified: false,
        preferred_username: Some("jun"),
        name: Some("Jun"),
    };
    let (outcome, _) = sign_in(&t, &who).await;
    assert_eq!(outcome.expect("linked"), LoginOutcome::Linked { user: jun });
    t.drop_now().await;
}

#[tokio::test]
async fn one_employee_number_for_two_listed_people_skips_both() {
    let t = FreshDb::migrated().await;
    let done = run(
        &t,
        &[
            member("sub-p", Some("SYN0120"), "P"),
            member("sub-q", Some("syn0120"), "Q"),
            member("sub-r", Some("SYN0121"), "R"),
        ],
    )
    .await;
    assert_eq!(done.skipped.get("staff_id_duplicate"), Some(&2), "{done:?}");
    assert_eq!(done.created, 1, "{done:?}");
    assert_eq!(
        scalar(
            &t,
            "SELECT count(*) FROM forge.users WHERE username = 'syn0120'"
        )
        .await,
        0
    );
    t.drop_now().await;
}

#[tokio::test]
async fn a_second_worker_finds_the_sync_busy() {
    let t = FreshDb::migrated().await;
    let mut holder = t.superuser().await;
    sqlx::query("SELECT pg_advisory_lock(hashtextextended('forge.directory_sync', 0))")
        .execute(&mut holder)
        .await
        .expect("lock");
    let busy = provision(
        &t.db,
        &system("req-directory"),
        ISSUER,
        &[member("sub-s", Some("SYN0122"), "S")],
        RULES,
    )
    .await
    .expect("no error");
    assert_eq!(busy, None);
    assert_eq!(scalar(&t, "SELECT count(*) FROM forge.users").await, 0);
    drop(holder);
    // Released (the holder's session ended): the next runs work, and a run
    // releases the lock itself (twice in a row).
    run(&t, &[member("sub-s", Some("SYN0122"), "S")]).await;
    run(&t, &[member("sub-s", Some("SYN0122"), "S")]).await;
    t.drop_now().await;
}

#[tokio::test]
async fn a_refused_person_is_skipped_and_counted_and_the_run_goes_on() {
    let t = FreshDb::migrated().await;
    // The username the employee number would give is taken by someone else.
    person(&t, "syn0105", None).await;
    // An administrator (like anyone) with the employee number is never linked here.
    let mut admin = NewUser::human("root2", "Root", "root2@example.test");
    admin.employee_number = Some("SYN0106".to_owned());
    admin.is_admin = true;
    users::create(&t.db, &system("req-admin"), &admin)
        .await
        .expect("admin");
    let mut no_mail = member("sub-d", Some("SYN0109"), "D");
    no_mail.email = None;
    let done = run(
        &t,
        &[
            member("sub-a", Some("SYN0105"), "A"),
            member("sub-b", Some("SYN0106"), "B"),
            member("sub-c", None, "C"),
            no_mail,
            member("sub-e", Some("bad id!"), "E"),
            member("sub-ok", Some("SYN0107"), "Ok Person"),
        ],
    )
    .await;
    assert_eq!(done.created, 1, "the good one still came through: {done:?}");
    assert_eq!(done.skipped_total(), 5, "{done:?}");
    for reason in [
        "username_unavailable",
        "existing_user_signs_in_first",
        "employee_number_missing",
        "email_missing",
        "claim_invalid",
    ] {
        assert_eq!(done.skipped.get(reason), Some(&1), "{reason}: {done:?}");
    }
    assert!(done.skipped_reasons().contains("username_unavailable:1"));
    assert_eq!(
        scalar(&t, "SELECT count(*) FROM forge.users WHERE is_admin").await,
        1,
        "never an administrator"
    );
    t.drop_now().await;
}

#[tokio::test]
async fn switched_off_or_vanished_people_are_never_created_or_touched() {
    let t = FreshDb::migrated().await;
    let mut off = member("sub-off", Some("SYN0110"), "Off");
    off.enabled = false;
    let done = run(&t, &[off.clone(), member("sub-on", Some("SYN0111"), "On")]).await;
    assert_eq!(done.not_enabled, 1, "{done:?}");
    assert_eq!(done.created, 1, "{done:?}");
    assert_eq!(
        scalar(
            &t,
            "SELECT count(*) FROM forge.users WHERE username = 'syn0110'"
        )
        .await,
        0
    );
    // An existing person switched off: counted, untouched (name and state).
    let mut on_now_off = member("sub-on", Some("SYN0111"), "Renamed While Off");
    on_now_off.enabled = false;
    let later = run(&t, &[on_now_off]).await;
    assert_eq!(later.not_enabled, 1, "{later:?}");
    // Gone from the list: nothing is disabled or deleted.
    let gone = run(&t, &[]).await;
    assert_eq!(gone.members, 0);
    assert_eq!(
        scalar(
            &t,
            "SELECT count(*) FROM forge.users WHERE username = 'syn0111' \
             AND state = 'active' AND display_name = 'On'"
        )
        .await,
        1
    );
    t.drop_now().await;
}

async fn sign_in(
    t: &FreshDb,
    who: &LoginIdentity<'_>,
) -> (Result<LoginOutcome, ForgeError>, Option<LoginAccount>) {
    let mut seen = None;
    let outcome = login_decided(
        &t.db,
        &ChangeContext::new(Actor::Anonymous, RequestId::parse("req-login").expect("id")),
        who,
        RULES,
        |account| {
            seen = Some(account);
            Ok(())
        },
    )
    .await;
    (outcome, seen)
}

fn mio<'a>(staff: Option<&'a str>, email: Option<&'a str>) -> LoginIdentity<'a> {
    LoginIdentity {
        issuer: ISSUER,
        subject: "sub-mio",
        employee_number: staff,
        email,
        email_verified: false,
        preferred_username: Some("mio"),
        name: Some("Mio"),
    }
}

#[tokio::test]
async fn the_first_sign_in_verifies_and_reuses_the_pre_provisioned_user() {
    let t = FreshDb::migrated().await;
    run(&t, &[member("sub-mio", Some("SYN0112"), "Mio")]).await;
    let user = users::id_by_username(&t.db, "syn0112").await.expect("user");
    let unverified = "SELECT count(*) FROM forge.user_identities \
                      WHERE subject = 'sub-mio' AND directory_unverified";
    assert_eq!(
        scalar(&t, unverified).await,
        1,
        "the list's link is unverified"
    );
    let (outcome, seen) = sign_in(&t, &mio(Some("syn0112"), Some("mio.real@example.test"))).await;
    assert_eq!(outcome.expect("signed in"), LoginOutcome::Existing { user });
    assert_eq!(seen, Some(LoginAccount::Active));
    assert_eq!(scalar(&t, unverified).await, 0, "confirmed by the token");
    assert_eq!(scalar(&t, "SELECT count(*) FROM forge.users").await, 1);
    assert_eq!(
        scalar(
            &t,
            "SELECT count(*) FROM forge.users WHERE email = 'mio.real@example.test'"
        )
        .await,
        1,
        "the token's e-mail replaces the list's"
    );
    let rows = t
        .json_rows("SELECT details FROM forge.audit_log WHERE action = 'user.identity_verified'")
        .await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["details"]["email_updated"], true);
    assert!(!format!("{rows:?}").contains("mio.real"), "{rows:?}");
    // Later sign-ins write nothing.
    let audits = scalar(&t, "SELECT count(*) FROM forge.audit_log").await;
    let (again, _) = sign_in(&t, &mio(Some("SYN0112"), None)).await;
    assert_eq!(again.expect("again"), LoginOutcome::Existing { user });
    assert_eq!(
        scalar(&t, "SELECT count(*) FROM forge.audit_log").await,
        audits
    );
    t.drop_now().await;
}

#[tokio::test]
async fn an_unverified_link_with_another_employee_number_is_refused() {
    let t = FreshDb::migrated().await;
    run(&t, &[member("sub-mio", Some("SYN0112"), "Mio")]).await;
    let user = users::id_by_username(&t.db, "syn0112").await.expect("user");
    for staff in [Some("SYN9999"), None] {
        let (outcome, seen) = sign_in(&t, &mio(staff, None)).await;
        let e = outcome.expect_err("refused");
        assert_eq!(e.code(), ErrorCode::IdentityLinkConflict);
        assert!(e.to_string().contains("directory_link_mismatch"), "{e}");
        assert_eq!(seen, None, "refused before the admission");
    }
    assert_eq!(
        scalar(
            &t,
            "SELECT count(*) FROM forge.user_identities WHERE directory_unverified"
        )
        .await,
        1,
        "still unverified"
    );
    // The portal's widget lookup applies the same check.
    let e =
        crate::portal::portal_user(&t.db, ISSUER, "sub-mio", Some("SYN9999"), true, RULES.rules)
            .await
            .expect_err("mismatch");
    assert_eq!(e.code(), ErrorCode::PortalUserNotLinked);
    assert!(e.to_string().contains("directory_link_mismatch"), "{e}");
    let found =
        crate::portal::portal_user(&t.db, ISSUER, "sub-mio", Some("syn0112"), true, RULES.rules)
            .await
            .expect("matches");
    assert_eq!(found.user, user);
    t.drop_now().await;
}

#[tokio::test]
async fn the_state_row_keeps_the_last_success_and_the_last_failure() {
    let t = FreshDb::migrated().await;
    assert_eq!(health(&t.db).await.expect("health"), None, "never ran");
    record_failure(&t.db, ErrorCode::DirectorySyncFailed, "timeout")
        .await
        .expect("failure");
    let h = health(&t.db).await.expect("health").expect("row");
    assert_eq!(h.success_age_secs, None);
    assert_eq!(h.failures, 1);
    assert_eq!(h.last_error_code.as_deref(), Some("FG-AUTH-0032"));
    assert_eq!(h.last_reason.as_deref(), Some("timeout"));
    let done = run(&t, &[member("sub-nao", Some("SYN0113"), "Nao")]).await;
    record_success(&t.db, &done).await.expect("success");
    let h = health(&t.db).await.expect("health").expect("row");
    assert_eq!(h.failures, 0);
    assert_eq!(h.last_error_code, None);
    assert_eq!(h.members, 1);
    assert!(h.success_age_secs.is_some_and(|a| a < 60));
    // A reason the CHECK would refuse is stored as `other`.
    record_failure(&t.db, ErrorCode::DirectorySyncFailed, "Bad Reason!")
        .await
        .expect("failure");
    let h = health(&t.db).await.expect("health").expect("row");
    assert_eq!(h.last_reason.as_deref(), Some("other"));
    assert_eq!(h.members, 1, "the last success's counts stay");
    t.drop_now().await;
}

#[tokio::test]
async fn the_directory_needs_the_employee_number_rules() {
    let t = FreshDb::migrated().await;
    let refused = provision(
        &t.db,
        &system("req-directory"),
        ISSUER,
        &[],
        LinkPolicy {
            auto_link: true,
            rules: LinkRules::VerifiedEmail,
        },
    )
    .await
    .expect_err("refused");
    assert_eq!(refused.code(), ErrorCode::Internal);
    t.drop_now().await;
}
