//! The content translation's records against a migrated database (plan 23).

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
    project: ProjectId,
    mr: i64,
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
    let created = projects::create(
        &t.db,
        &system("req-p-tr"),
        &NewProject::new("tr", alice.namespace_id, "tr", alice.user_id),
    )
    .await
    .expect("project");
    let p = created.project_id.get();
    let a = alice.user_id.get();
    t.commit_audited(
        ("project", p),
        &[
            format!(
                "INSERT INTO forge.merge_request_counters (project_id, last_iid) VALUES ({p}, 1)"
            ),
            format!(
            "INSERT INTO forge.merge_requests (project_id, iid, title, description, author_id, \
               source_branch, target_branch, head_sha) VALUES ({p}, 1, \
               'ログイン画面の不具合を直します', 'Synthetic description.', {a}, \
               'refs/heads/f1', 'refs/heads/main', '{}')",
            "a".repeat(40)
        ),
        ],
    )
    .await;
    let rows = t
        .json_rows(&format!(
            "SELECT id FROM forge.merge_requests WHERE project_id = {p}"
        ))
        .await;
    let mr = rows[0]["id"].as_i64().expect("mr id");
    World {
        t,
        project: created.project_id,
        mr,
    }
}

fn job(w: &World, field: &str, sha: char, origin: Origin) -> NewJob {
    NewJob {
        subject_kind: SubjectKind::MergeRequest,
        subject_id: w.mr,
        project: w.project,
        field: field.to_owned(),
        source_sha256: sha.to_string().repeat(64),
        target: Lang::En,
        origin,
        input_class: InputClass::Internal,
        skipped: false,
        requested_by: None,
    }
}

#[tokio::test]
async fn on_demand_jobs_come_before_backfill_and_a_new_hash_resets() {
    let w = world().await;
    let db = &w.t.db;
    assert!(enqueue(db, &job(&w, "description", 'a', Origin::Backfill))
        .await
        .expect("backfill"));
    assert!(enqueue(db, &job(&w, "title", 'b', Origin::Backfill))
        .await
        .expect("backfill"));
    // The same hash again: nothing changes.
    assert!(!enqueue(db, &job(&w, "title", 'b', Origin::Backfill))
        .await
        .expect("same"));
    // A person asks for the title: it moves ahead of the older backfill.
    assert!(enqueue(db, &job(&w, "title", 'b', Origin::OnDemand))
        .await
        .expect("on demand"));
    let due_now = due(db, 10).await.expect("due");
    assert_eq!(
        due_now.iter().map(|j| j.field.as_str()).collect::<Vec<_>>(),
        vec!["title", "description"]
    );
    assert!(due_now[0].on_demand);
    // A failure, then the source changes: the job starts over.
    assert!(!retry(db, due_now[0].id, "FG-LLM-0011", 600)
        .await
        .expect("retry"));
    assert_eq!(
        due(db, 10).await.expect("due").len(),
        1,
        "waits its backoff"
    );
    assert!(enqueue(db, &job(&w, "title", 'c', Origin::Backfill))
        .await
        .expect("edited"));
    let again = jobs_of(db, SubjectKind::MergeRequest, w.mr, Lang::En)
        .await
        .expect("jobs");
    let title = again.iter().find(|j| j.field == "title").expect("title");
    assert_eq!(title.source_sha256, "c".repeat(64));
    assert_eq!(title.attempts, 0);
    assert_eq!(title.state, JobState::Pending);
    assert_eq!(title.last_error, None);
}

#[tokio::test]
async fn a_job_fails_after_its_attempts() {
    let w = world().await;
    let db = &w.t.db;
    enqueue(db, &job(&w, "title", 'a', Origin::Backfill))
        .await
        .expect("job");
    let id = due(db, 1).await.expect("due")[0].id;
    for i in 1..=MAX_ATTEMPTS {
        let failed = retry(db, id, "FG-LLM-0001", 0).await.expect("retry");
        assert_eq!(failed, i == MAX_ATTEMPTS, "attempt {i}");
    }
    let jobs = jobs_of(db, SubjectKind::MergeRequest, w.mr, Lang::En)
        .await
        .expect("jobs");
    assert_eq!(jobs[0].state, JobState::Failed);
    assert_eq!(jobs[0].last_error.as_deref(), Some("FG-LLM-0001"));
    assert!(due(db, 10).await.expect("due").is_empty());
}

fn translation(chunk: char, body: &str, class: InputClass) -> NewTranslation {
    NewTranslation {
        chunk_sha256: chunk.to_string().repeat(64),
        source: Lang::Ja,
        target: Lang::En,
        prompt_version: 1,
        model: "qwen3:27b".to_owned(),
        model_digest: "d".repeat(64),
        body: body.to_owned(),
        input_class: class,
        llm_request_id: None,
    }
}

#[tokio::test]
async fn chunks_are_cached_once_and_a_confidential_source_raises_the_class() {
    let w = world().await;
    let db = &w.t.db;
    assert!(store(
        db,
        &translation('1', "Fixes the login screen.", InputClass::Internal)
    )
    .await
    .expect("stored"));
    assert!(
        !store(db, &translation('1', "Other words.", InputClass::Internal))
            .await
            .expect("kept")
    );
    assert!(store(
        db,
        &translation('1', "Other words.", InputClass::Confidential)
    )
    .await
    .expect("raised"));
    let keys = vec!["1".repeat(64), "2".repeat(64)];
    let rows = chunk_rows(db, &keys, Lang::En, 1).await.expect("rows");
    assert_eq!(rows.len(), 1);
    let row = &rows[&"1".repeat(64)];
    assert_eq!(
        row.body, "Fixes the login screen.",
        "the first translation stays"
    );
    assert_eq!(row.input_class, InputClass::Confidential);
    assert!(cached(db, &keys, Lang::En, 1, Some(&"e".repeat(64)))
        .await
        .expect("other model")
        .is_empty());
    assert!(chunk_rows(db, &keys, Lang::En, 2)
        .await
        .expect("v2")
        .is_empty());
}

#[tokio::test]
async fn the_sweep_keeps_used_chunks_and_drops_orphans_after_thirty_days() {
    let w = world().await;
    let db = &w.t.db;
    store(db, &translation('1', "kept", InputClass::Internal))
        .await
        .expect("1");
    store(db, &translation('2', "orphan", InputClass::Internal))
        .await
        .expect("2");
    enqueue(db, &job(&w, "title", 'a', Origin::Backfill))
        .await
        .expect("job");
    let id = due(db, 1).await.expect("due")[0].id;
    finish(db, id, &["1".repeat(64)], InputClass::Internal, "qwen3:27b")
        .await
        .expect("done");
    w.t.exec_superuser(
        "UPDATE forge.content_translations SET last_used_at = now() - interval '31 days'",
    )
    .await;
    let swept = sweep(db).await.expect("sweep");
    assert_eq!(swept.translations, 1);
    let left = chunk_rows(db, &["1".repeat(64), "2".repeat(64)], Lang::En, 1)
        .await
        .expect("rows");
    assert!(left.contains_key(&"1".repeat(64)), "a done job uses it");
    assert!(!left.contains_key(&"2".repeat(64)));
    let h = health(db).await.expect("health");
    assert_eq!((h.pending, h.translations), (0, 1));
}

#[tokio::test]
async fn done_jobs_expire_after_thirty_days_and_then_their_chunks() {
    let w = world().await;
    let db = &w.t.db;
    store(db, &translation('1', "kept once", InputClass::Internal))
        .await
        .expect("1");
    let mut skipped = job(&w, "description", 'b', Origin::Backfill);
    skipped.skipped = true;
    enqueue(db, &skipped).await.expect("skipped");
    enqueue(db, &job(&w, "title", 'a', Origin::Backfill))
        .await
        .expect("job");
    let id = due(db, 1).await.expect("due")[0].id;
    finish(db, id, &["1".repeat(64)], InputClass::Internal, "qwen3:27b")
        .await
        .expect("done");
    w.t.exec_superuser(
        "UPDATE forge.translation_jobs SET updated_at = now() - interval '31 days';          UPDATE forge.content_translations SET last_used_at = now() - interval '31 days'",
    )
    .await;
    let swept = sweep(db).await.expect("sweep");
    assert_eq!(
        (swept.jobs, swept.translations),
        (2, 1),
        "done and skipped, then the chunk"
    );
    assert!(jobs_of(db, SubjectKind::MergeRequest, w.mr, Lang::En)
        .await
        .expect("jobs")
        .is_empty());
}

#[tokio::test]
async fn a_persons_requests_are_capped_by_requested_at_in_one_transaction() {
    let w = world().await;
    let db = &w.t.db;
    let user = UserId::new(
        w.t.json_rows("SELECT id FROM forge.users WHERE username = 'alice'")
            .await[0]["id"]
            .as_i64()
            .expect("alice"),
    );
    let mr = MergeRequestId::new(w.mr);
    // Title and description into three languages: some are skipped rows,
    // every written row counts.
    let first = request_merge_request(db, mr, &Lang::ALL, user, 2)
        .await
        .expect("request");
    assert_eq!(first.written, 2, "only the allowance is written");
    assert!(first.limited);
    assert_eq!(requests_last_minute(db, user).await.expect("count"), 2);
    let again = request_merge_request(db, mr, &Lang::ALL, user, 2)
        .await
        .expect("request");
    assert_eq!((again.written, again.limited), (0, true));
    // Another change of the same rows (a backfill) does not count: the
    // limit reads requested_at, not updated_at.
    w.t.exec_superuser(
        "UPDATE forge.translation_jobs SET requested_at = now() - interval '2 minutes'",
    )
    .await;
    enqueue(db, &job(&w, "title", 'c', Origin::Backfill))
        .await
        .expect("backfill");
    assert_eq!(requests_last_minute(db, user).await.expect("count"), 0);
    let later = request_merge_request(db, mr, &[Lang::Id], user, 2)
        .await
        .expect("request");
    assert!(later.written >= 1);
}

#[tokio::test]
async fn backfill_finds_merge_requests_without_jobs_or_changed_since() {
    let w = world().await;
    let db = &w.t.db;
    let found = backfill_merge_requests(db, 30, 10).await.expect("found");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].mr.get(), w.mr);
    let mut seen = job(&w, "title", 'a', Origin::Backfill);
    seen.skipped = true;
    enqueue(db, &seen).await.expect("seen");
    assert!(backfill_merge_requests(db, 30, 10)
        .await
        .expect("none")
        .is_empty());
    let texts = mr_texts(db, MergeRequestId::new(w.mr))
        .await
        .expect("texts")
        .expect("there");
    assert_eq!(texts.title, "ログイン画面の不具合を直します");
    assert!(texts.notes.is_empty());
    let (minute, _day) = local_clock(db, "Asia/Tokyo").await.expect("clock");
    assert!(minute < 1440);
}
