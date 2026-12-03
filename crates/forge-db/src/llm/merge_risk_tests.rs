//! The AI merge risk records against a migrated database (plan 22 stage 1).

use forge_core::RequestId;

use super::*;
use crate::change::{Actor, ChangeContext};
use crate::projects::{self, NewProject};
use crate::test_support::*;
use crate::users::{self, NewUser};

fn system(request: &str) -> ChangeContext {
    ChangeContext::new(Actor::System, RequestId::parse(request).expect("id"))
}

struct World {
    t: FreshDb,
    alice: i64,
    ns: forge_core::NamespaceId,
}

async fn world() -> World {
    let t = FreshDb::migrated().await;
    let alice = users::create(
        &t.db,
        &system("req-user-alice"),
        &NewUser::human("alice", "alice", "alice@example.test"),
    )
    .await
    .expect("alice");
    World {
        t,
        alice: alice.user_id.get(),
        ns: alice.namespace_id,
    }
}

/// A project `name` with auto-merge `mode` (`None`: no row, i.e. `full`)
/// and one merge request per `(head, draft, state)`.
async fn project(w: &World, name: &str, mode: Option<&str>, mrs: &[(char, bool, &str)]) -> i64 {
    let created = projects::create(
        &w.t.db,
        &system(&format!("req-p-{name}")),
        &NewProject::new(name, w.ns, name, forge_core::UserId::new(w.alice)),
    )
    .await
    .expect("project");
    let p = created.project_id.get();
    if let Some(mode) = mode {
        w.t.exec_superuser(&format!(
            "INSERT INTO forge.project_auto_merge (project_id, mode) VALUES ({p}, '{mode}')"
        ))
        .await;
    }
    let mut statements = vec![format!(
        "INSERT INTO forge.merge_request_counters (project_id, last_iid) VALUES ({p}, {})",
        mrs.len()
    )];
    for (i, (head, draft, state)) in mrs.iter().enumerate() {
        let iid = i + 1;
        statements.push(format!(
            "INSERT INTO forge.merge_requests (project_id, iid, title, author_id, source_branch, \
               target_branch, head_sha, draft, state, closed_at, closed_by) VALUES ({p}, {iid}, \
               'synthetic', {a}, 'refs/heads/f{iid}', 'refs/heads/main', '{}', {draft}, \
               '{state}', {closed}, {closed_by})",
            head.to_string().repeat(40),
            a = w.alice,
            closed = if *state == "closed" { "now()" } else { "NULL" },
            closed_by = if *state == "closed" {
                w.alice.to_string()
            } else {
                "NULL".to_owned()
            },
        ));
        statements.push(format!(
            "INSERT INTO forge.merge_request_versions (merge_request_id, project_id, version_no, \
               head_sha, base_sha, merge_base_sha) SELECT id, {p}, 1, head_sha, '{base}', \
               '{base}' FROM forge.merge_requests WHERE project_id = {p} AND iid = {iid}",
            base = "e".repeat(40)
        ));
    }
    w.t.commit_audited(("project", p), &statements).await;
    p
}

fn heads(c: &[RiskCandidate]) -> Vec<String> {
    let mut out: Vec<String> = c.iter().map(|c| c.head_sha.clone()).collect();
    out.sort();
    out
}

fn unavailable(c: &RiskCandidate) -> NewRiskRecord {
    NewRiskRecord {
        mr: c.mr,
        project: c.project,
        head_sha: c.head_sha.clone(),
        prompt_version: 1,
        outcome: RiskOutcome::Unavailable,
        level: None,
        class: None,
        evidence: serde_json::json!([]),
        dropped_evidence: 0,
        downgraded: false,
        input_class: InputClass::Internal,
        hunks_sent: 2,
        hunks_left_out: 0,
        adjacent_left_out: 0,
        hunk_cut: false,
        partial: false,
        error_code: Some("FG-LLM-0009".to_owned()),
        cause_code: Some("FG-LLM-0001".to_owned()),
        llm_request_id: None,
        model: Some("qwen3.8:27b".to_owned()),
        request_id: "req-risk-1".to_owned(),
    }
}

#[tokio::test]
async fn only_heads_of_projects_whose_auto_merge_acts_are_candidates() {
    let w = world().await;
    let _off = project(&w, "off", Some("off"), &[('1', false, "open")]).await;
    let _reserve = project(&w, "res", Some("reserve"), &[('2', false, "open")]).await;
    let _cond = project(&w, "cond", Some("conditional"), &[('3', false, "open")]).await;
    let _full = project(
        &w,
        "full",
        None,
        &[
            ('4', false, "open"),
            ('5', true, "open"),
            ('6', false, "closed"),
        ],
    )
    .await;
    let found = risk_candidates(&w.t.db, 20, 1).await.expect("candidates");
    assert_eq!(heads(&found), ["3".repeat(40), "4".repeat(40)]);
    // `full` while the instance does not allow it is `reserve`: not acting.
    w.t.exec_superuser("UPDATE forge.auto_merge_instance SET allow_full_auto = false WHERE id = 1")
        .await;
    let found = risk_candidates(&w.t.db, 20, 1).await.expect("candidates");
    assert_eq!(heads(&found), ["3".repeat(40)]);
    w.t.drop_now().await;
}

/// Ages every record of the test database by `secs`.
async fn age(w: &World, secs: i64) {
    w.t.exec_superuser(&format!(
        "UPDATE forge.llm_merge_risk SET created_at = created_at - interval '{secs} seconds'"
    ))
    .await;
}

/// Review MEDIUM 3: an unavailable head is asked again after a growing
/// wait, at most 3 attempts; an answer is final. An unavailable record has
/// no level.
#[tokio::test]
async fn an_unavailable_head_is_retried_with_backoff_at_most_three_times() {
    let w = world().await;
    let p = project(&w, "full", None, &[('4', false, "open")]).await;
    let found = risk_candidates(&w.t.db, 20, 1).await.expect("candidates");
    assert_eq!(found.len(), 1);
    for attempt in 1..=3 {
        assert!(
            record(&w.t.db, &unavailable(&found[0]))
                .await
                .expect("written"),
            "attempt {attempt}"
        );
        // Not before the wait: 30 min, then 60 min.
        assert!(risk_candidates(&w.t.db, 20, 1)
            .await
            .expect("candidates")
            .is_empty());
        age(&w, RETRY_AFTER_SECS * 2_i64.pow(attempt - 1) + 1).await;
    }
    // Three attempts: never asked again, and a fourth write is refused.
    assert!(risk_candidates(&w.t.db, 20, 1)
        .await
        .expect("candidates")
        .is_empty());
    assert!(!record(&w.t.db, &unavailable(&found[0]))
        .await
        .expect("capped"));
    let attempts =
        w.t.json_rows("SELECT attempt FROM forge.llm_merge_risk ORDER BY attempt")
            .await;
    assert_eq!(attempts.len(), 3);
    // A new prompt version asks again.
    assert_eq!(
        risk_candidates(&w.t.db, 20, 2)
            .await
            .expect("candidates")
            .len(),
        1
    );
    let stored = latest(&w.t.db, found[0].mr, Some(found[0].head_sha.as_str()))
        .await
        .expect("read")
        .expect("one");
    assert_eq!(stored.attempt, 3);
    assert_eq!(stored.outcome, RiskOutcome::Unavailable);
    assert_eq!(stored.level, None);
    assert_eq!(stored.error_code.as_deref(), Some("FG-LLM-0009"));
    assert_eq!(stored.cause_code.as_deref(), Some("FG-LLM-0001"));
    assert!(stored.created_at.ends_with('Z'));
    // The table refuses an unavailable record that names a level, and an
    // assessed one without a level.
    for (outcome, level) in [("unavailable", "'stop'"), ("assessed", "NULL")] {
        let sql = format!(
            "INSERT INTO forge.llm_merge_risk (merge_request_id, project_id, head_sha, \
               prompt_version, outcome, level, class, input_class, error_code, request_id) \
             VALUES ({}, {p}, '{}', 3, '{outcome}', {level}, 'leak', 'internal', \
               'FG-LLM-0009', 'r')",
            found[0].mr.get(),
            "4".repeat(40)
        );
        let bad = sqlx::raw_sql(&sql)
            .execute(&mut w.t.superuser().await)
            .await;
        assert!(bad.is_err(), "{outcome} with level {level}");
    }
    // One head, counted once whatever its attempts.
    let h = health(&w.t.db, 86_400 * 2).await.expect("health");
    assert_eq!(h.unavailable, 1);
    assert_eq!(h.response_percent(), Some(0));
    w.t.drop_now().await;
}

#[tokio::test]
async fn an_assessed_record_keeps_its_level_class_and_evidence() {
    let w = world().await;
    let _p = project(&w, "full", None, &[('4', false, "open")]).await;
    let found = risk_candidates(&w.t.db, 20, 1).await.expect("candidates");
    assert!(record(&w.t.db, &unavailable(&found[0]))
        .await
        .expect("first"));
    age(&w, RETRY_AFTER_SECS + 1).await;
    assert_eq!(
        risk_candidates(&w.t.db, 20, 1).await.expect("retry").len(),
        1
    );
    let r = NewRiskRecord {
        outcome: RiskOutcome::Assessed,
        level: Some(AiLevel::Stop),
        class: Some(AiClass::Leak),
        evidence: serde_json::json!([{"path": "src/a.rs", "line": 3, "quote": "info!(email)"}]),
        error_code: None,
        cause_code: None,
        llm_request_id: None,
        ..unavailable(&found[0])
    };
    assert!(record(&w.t.db, &r).await.expect("written"));
    // An answer is final for the head.
    age(&w, 86_400).await;
    assert!(risk_candidates(&w.t.db, 20, 1)
        .await
        .expect("final")
        .is_empty());
    // A record of an older head written later: the current head's wins.
    let older = NewRiskRecord {
        head_sha: "9".repeat(40),
        ..unavailable(&found[0])
    };
    assert!(record(&w.t.db, &older).await.expect("older head"));
    let stored = latest(&w.t.db, found[0].mr, Some(found[0].head_sha.as_str()))
        .await
        .expect("read")
        .expect("one");
    assert_eq!(stored.attempt, 2);
    assert_eq!(stored.level, Some(AiLevel::Stop));
    assert_eq!(stored.class, Some(AiClass::Leak));
    assert_eq!(stored.evidence[0]["quote"], "info!(email)");
    let any = latest(&w.t.db, found[0].mr, None)
        .await
        .expect("read")
        .expect("one");
    assert_eq!(any.head_sha, "9".repeat(40), "without a head: the newest");
    // The answered head counts as assessed (its unavailable attempt is not
    // a second head); the older head's lone unavailable record is one more.
    let h = health(&w.t.db, 86_400 * 3).await.expect("health");
    assert_eq!((h.assessed, h.unavailable), (1, 1));
    assert_eq!(h.response_percent(), Some(50));
    w.t.drop_now().await;
}
