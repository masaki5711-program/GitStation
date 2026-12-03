use forge_core::ProjectId;

use super::*;

fn row(body: &str, class: InputClass) -> store::ChunkRow {
    store::ChunkRow {
        chunk_sha256: String::new(),
        source: Lang::Ja,
        body: body.to_owned(),
        prompt_version: 1,
        model: "other-project-model:1b".to_owned(),
        input_class: class,
        created_at: "2020-01-01T00:00:00Z".to_owned(),
    }
}

const TITLE: &str = "ログイン画面の不具合を直します";

fn rows(class: InputClass) -> HashMap<String, store::ChunkRow> {
    let mut m = HashMap::new();
    m.insert(
        translate::sha256_hex(TITLE),
        row("Fix the login screen bug", class),
    );
    m
}

fn job(state: JobState, text: &str, class: InputClass) -> store::Job {
    store::Job {
        id: 1,
        subject_kind: SubjectKind::MergeRequest,
        subject_id: 9,
        project: ProjectId::new(2),
        field: "title".to_owned(),
        source_sha256: translate::sha256_hex(text),
        target: Lang::En,
        on_demand: true,
        state,
        attempts: 0,
        input_class: class,
        last_error: None,
        model: (state == JobState::Done).then(|| "qwen3:27b".to_owned()),
        updated_at: "2026-12-03T00:00:00Z".to_owned(),
    }
}

fn view(job: Option<&store::Job>, cache: InputClass, enabled: bool, agent: bool) -> FieldView {
    field_view(
        "title",
        TITLE,
        Lang::En,
        600,
        &rows(cache),
        job,
        enabled,
        agent,
    )
}

#[test]
fn ready_only_from_this_merge_requests_own_done_job() {
    let done = job(JobState::Done, TITLE, InputClass::Internal);
    let v = view(Some(&done), InputClass::Internal, true, false);
    assert_eq!(v.state, FieldState::Ready);
    assert_eq!(v.body.as_deref(), Some("Fix the login screen bug"));
    assert_eq!(v.source_lang, Some(Lang::Ja));
    // The job's own model and time, never the shared cache row's.
    assert_eq!(v.model.as_deref(), Some("qwen3:27b"));
    assert_eq!(v.translated_at.as_deref(), Some("2026-12-03T00:00:00Z"));
    // A cached chunk without this subject's job is not shown (no oracle).
    let v = view(None, InputClass::Internal, true, false);
    assert_eq!(v.state, FieldState::Pending);
    assert_eq!((v.body, v.model, v.translated_at), (None, None, None));
    let pending = job(JobState::Pending, TITLE, InputClass::Internal);
    assert_eq!(
        view(Some(&pending), InputClass::Internal, true, false).state,
        FieldState::Pending
    );
    // A job done for another text (the title was edited) is not this one.
    let old = job(JobState::Done, "古いタイトルです", InputClass::Internal);
    assert_eq!(
        view(Some(&old), InputClass::Internal, true, false).state,
        FieldState::Pending
    );
}

#[test]
fn a_confidential_source_is_withheld_from_agents() {
    // The job read a confidential merge request; the shared row says internal.
    let done = job(JobState::Done, TITLE, InputClass::Confidential);
    let v = view(Some(&done), InputClass::Internal, true, true);
    assert_eq!(v.state, FieldState::Withheld);
    assert_eq!(v.body, None, "never the words");
    assert_eq!(
        view(Some(&done), InputClass::Internal, true, false).state,
        FieldState::Ready
    );
    // A confidential cache row raises an internal job too.
    let internal = job(JobState::Done, TITLE, InputClass::Internal);
    assert_eq!(
        view(Some(&internal), InputClass::Confidential, true, true).state,
        FieldState::Withheld
    );
}

#[test]
fn missing_chunks_are_pending_or_unavailable() {
    let none = HashMap::new();
    let pending = job(JobState::Pending, TITLE, InputClass::Internal);
    let v = field_view(
        "title",
        TITLE,
        Lang::En,
        600,
        &none,
        Some(&pending),
        true,
        false,
    );
    assert_eq!(v.state, FieldState::Pending);
    let failed = job(JobState::Failed, TITLE, InputClass::Internal);
    let v = field_view(
        "title",
        TITLE,
        Lang::En,
        600,
        &none,
        Some(&failed),
        true,
        false,
    );
    assert_eq!(v.state, FieldState::Unavailable);
    let v = field_view("title", TITLE, Lang::En, 600, &none, None, false, false);
    assert_eq!(v.state, FieldState::Unavailable, "translation is off");
    let done = job(JobState::Done, TITLE, InputClass::Internal);
    let v = field_view(
        "title",
        TITLE,
        Lang::En,
        600,
        &none,
        Some(&done),
        true,
        false,
    );
    assert_eq!(
        v.state,
        FieldState::Unavailable,
        "a swept chunk never polls forever"
    );
    let v = field_view("title", TITLE, Lang::Ja, 600, &none, None, true, false);
    assert_eq!(v.state, FieldState::SameLanguage);
    let v = field_view("note:1", "LGTM", Lang::Ja, 600, &none, None, true, false);
    assert_eq!(v.state, FieldState::Skipped);
}
