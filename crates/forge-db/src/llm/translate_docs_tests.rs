//! Wiki pages and documents as translation sources (plan 23 phase 2)
//! against a migrated database. Synthetic data.

use forge_core::RequestId;

use super::super::{due, sweep, JobState};
use super::*;
use crate::change::{Actor, ChangeContext};
use crate::projects::{self, NewProject};
use crate::test_support::*;
use crate::users::{self, NewUser};

fn system(request: &str) -> ChangeContext {
    ChangeContext::new(Actor::System, RequestId::parse(request).expect("id"))
}

const SPEC: &str = "\nこの仕様は搬送装置のベルトの幅を決めます。\n\n## 範囲\n\nベルトの幅は 12 mm とし、温度は 40 °C までとします。\n\n## 制限\n\n速度は毎分 3 m を超えてはいけません。\n";

struct World {
    t: FreshDb,
    spec: ProjectId,
    wiki: ProjectId,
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
    let project = |path: &'static str| {
        let db = t.db.clone();
        let ns = alice.namespace_id;
        let owner = alice.user_id;
        async move {
            projects::create(
                &db,
                &system(&format!("req-p-{path}")),
                &NewProject::new(path, ns, path, owner),
            )
            .await
            .expect("project")
            .project_id
        }
    };
    let spec = project("spec").await;
    let owner = project("owner").await;
    let wiki = project("owner-wiki").await;
    t.exec_superuser(&format!(
        "INSERT INTO forge.project_wikis (project_id, wiki_project_id, linked_by) \
         VALUES ({}, {}, {})",
        owner.get(),
        wiki.get(),
        alice.user_id.get()
    ))
    .await;
    World { t, spec, wiki }
}

impl World {
    async fn entry(&self, project: ProjectId, path: &str, body: &str, class: &str) {
        self.t
            .exec_superuser(&format!(
                "INSERT INTO forge.search_entries (source_kind, project_id, source_key, title, \
                   body_text, tokens, classification, source_updated_at) \
                 VALUES ('document', {}, '{path}', 't', '{body}', ''::tsvector, '{class}', now()) \
                 ON CONFLICT (source_kind, project_id, source_key) DO UPDATE SET \
                   body_text = EXCLUDED.body_text, classification = EXCLUDED.classification, \
                   indexed_at = clock_timestamp()",
                project.get()
            ))
            .await;
    }

    async fn jobs(&self) -> Vec<serde_json::Value> {
        self.t
            .json_rows(
                "SELECT subject_kind, field, target_lang, state, input_class \
                 FROM forge.translation_jobs ORDER BY subject_kind, field, target_lang",
            )
            .await
    }
}

async fn run_backfill(db: &Db) -> usize {
    let found = backfill_documents(db, MAX_DUE).await.expect("backfill");
    for doc in &found {
        enqueue_source(db, doc.kind, doc.project, &doc.path, &Lang::ALL)
            .await
            .expect("enqueue");
        mark_seen(db, doc).await.expect("seen");
    }
    found.len()
}

#[test]
fn ids_and_fields_are_named_from_the_path() {
    assert_eq!(original_id("specs/SPEC-0001.md"), Some("SPEC-0001"));
    assert_eq!(original_id("SPEC-0001.en.md"), None, "a translation");
    assert_eq!(original_id("README.txt"), None);
    assert_eq!(parse_doc_field("doc:SPEC-0001#2"), Some(("SPEC-0001", 2)));
    assert_eq!(parse_doc_field("page:a.md"), None);
    assert!(valid_id("REQ-0001"));
    assert!(!valid_id("a/b") && !valid_id("") && !valid_id("x'y"));
}

#[tokio::test]
async fn the_backfill_enqueues_sections_of_originals_once_until_they_change() {
    let w = world().await;
    let db = &w.t.db;
    w.entry(w.spec, "specs/SPEC-0001.md", SPEC, "internal")
        .await;
    // A person's English translation wins: no English job.
    w.entry(w.spec, "specs/SPEC-0001.en.md", "The belt.", "internal")
        .await;
    w.entry(w.wiki, "WIKI-0001.md", SPEC, "confidential").await;
    assert_eq!(run_backfill(db).await, 2, "the two originals");
    let jobs = w.jobs().await;
    let doc: Vec<_> = jobs
        .iter()
        .filter(|j| j["subject_kind"] == "document")
        .collect();
    // Three sections × ja (same language → skipped) and id.
    assert_eq!(doc.len(), 6, "{jobs:?}");
    assert!(doc.iter().all(|j| j["target_lang"] != "en"), "{doc:?}");
    assert!(doc.iter().any(|j| j["field"] == "doc:SPEC-0001#1"
        && j["target_lang"] == "id"
        && j["state"] == "pending"));
    assert!(doc
        .iter()
        .all(|j| j["target_lang"] != "ja" || j["state"] == "skipped"));
    let wiki: Vec<_> = jobs
        .iter()
        .filter(|j| j["subject_kind"] == "wiki_page")
        .collect();
    assert_eq!(wiki.len(), 3, "one page × three languages");
    assert!(wiki
        .iter()
        .all(|j| j["field"] == "page:WIKI-0001.md" && j["input_class"] == "confidential"));
    // Seen: nothing again until the tip changes.
    assert_eq!(run_backfill(db).await, 0);
    let edited = SPEC.replace("3 m", "5 m");
    w.entry(w.spec, "specs/SPEC-0001.md", &edited, "internal")
        .await;
    assert_eq!(run_backfill(db).await, 1, "indexed again: enqueued again");
    w.t.drop_now().await;
}

#[tokio::test]
async fn the_worker_reads_a_section_and_drops_what_is_gone() {
    let w = world().await;
    let db = &w.t.db;
    w.entry(w.spec, "SPEC-0002.md", SPEC, "internal").await;
    run_backfill(db).await;
    let pending = due(db, MAX_DUE).await.expect("due");
    let job = pending
        .iter()
        .find(|j| j.field == "doc:SPEC-0002#2" && j.target == Lang::En)
        .expect("a section job");
    let (text, class) = job_text(db, job).await.expect("read").expect("there");
    assert!(text.starts_with("## 制限"), "{text}");
    assert_eq!(class, InputClass::Internal);
    // A person's translation into English arrives: the job is gone.
    w.entry(w.spec, "SPEC-0002.en.md", "Speed.", "internal")
        .await;
    assert_eq!(job_text(db, job).await.expect("read"), None);
    // Too large: an empty text (the worker marks the job skipped).
    let other = pending
        .iter()
        .find(|j| j.field == "doc:SPEC-0002#2" && j.target == Lang::Id)
        .expect("id job");
    let big = format!("{SPEC}{}", "あ".repeat(MAX_DOC_CHARS));
    w.entry(w.spec, "SPEC-0002.md", &big, "internal").await;
    let (text, _) = job_text(db, other).await.expect("read").expect("there");
    assert!(text.is_empty());
    // A section removed at the tip: gone.
    w.entry(
        w.spec,
        "SPEC-0002.md",
        "\n本文だけの短い文書になりました。\n",
        "internal",
    )
    .await;
    assert_eq!(job_text(db, other).await.expect("read"), None);
    assert_eq!(JobState::parse("skipped"), Some(JobState::Skipped));
    w.t.drop_now().await;
}

#[tokio::test]
async fn an_unknown_mark_is_confidential_and_the_sweep_drops_marks_of_gone_rows() {
    let w = world().await;
    let db = &w.t.db;
    w.entry(w.spec, "SPEC-0003.md", SPEC, "confidential").await;
    let src = source_of_id(db, w.spec, "SPEC-0003")
        .await
        .expect("read")
        .expect("there");
    assert_eq!(src.class, InputClass::Confidential);
    assert!(!src.too_large);
    assert!(is_wiki(db, w.wiki).await.expect("wiki"));
    assert!(!is_wiki(db, w.spec).await.expect("not a wiki"));
    run_backfill(db).await;
    w.t.exec_superuser("DELETE FROM forge.search_entries WHERE source_key = 'SPEC-0003.md'")
        .await;
    sweep(db).await.expect("sweep");
    let marks =
        w.t.json_rows("SELECT source_key FROM forge.translation_sources")
            .await;
    assert!(marks.is_empty(), "{marks:?}");
    w.t.drop_now().await;
}
