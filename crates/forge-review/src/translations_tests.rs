use super::*;

fn row(body: &str, class: InputClass) -> store::ChunkRow {
    store::ChunkRow {
        chunk_sha256: String::new(),
        source: Lang::Ja,
        body: body.to_owned(),
        prompt_version: 1,
        model: "qwen3:27b".to_owned(),
        input_class: class,
        created_at: "2026-12-03T00:00:00Z".to_owned(),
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

#[test]
fn a_cached_translation_is_ready_with_its_model() {
    let v = field_view(
        "title",
        TITLE,
        Lang::En,
        1200,
        &rows(InputClass::Internal),
        Some(JobState::Done),
        true,
        false,
    );
    assert_eq!(v.state, FieldState::Ready);
    assert_eq!(v.body.as_deref(), Some("Fix the login screen bug"));
    assert_eq!(v.source_lang, Some(Lang::Ja));
    assert_eq!(v.model.as_deref(), Some("qwen3:27b"));
    // An agent reads an internal translation as it reads the title.
    let v = field_view(
        "title",
        TITLE,
        Lang::En,
        1200,
        &rows(InputClass::Internal),
        None,
        true,
        true,
    );
    assert_eq!(v.state, FieldState::Ready);
}

#[test]
fn a_confidential_translation_is_withheld_from_agents() {
    let v = field_view(
        "title",
        TITLE,
        Lang::En,
        1200,
        &rows(InputClass::Confidential),
        None,
        true,
        true,
    );
    assert_eq!(v.state, FieldState::Withheld);
    assert_eq!(v.body, None, "never the words");
    let v = field_view(
        "title",
        TITLE,
        Lang::En,
        1200,
        &rows(InputClass::Confidential),
        None,
        true,
        false,
    );
    assert_eq!(
        v.state,
        FieldState::Ready,
        "a person reads it like the source"
    );
}

#[test]
fn missing_chunks_are_pending_or_unavailable() {
    let none = HashMap::new();
    let v = field_view(
        "title",
        TITLE,
        Lang::En,
        1200,
        &none,
        Some(JobState::Pending),
        true,
        false,
    );
    assert_eq!(v.state, FieldState::Pending);
    let v = field_view(
        "title",
        TITLE,
        Lang::En,
        1200,
        &none,
        Some(JobState::Failed),
        true,
        false,
    );
    assert_eq!(v.state, FieldState::Unavailable);
    let v = field_view("title", TITLE, Lang::En, 1200, &none, None, false, false);
    assert_eq!(v.state, FieldState::Unavailable, "translation is off");
    let v = field_view("title", TITLE, Lang::Ja, 1200, &none, None, true, false);
    assert_eq!(v.state, FieldState::SameLanguage);
    let v = field_view("note:1", "LGTM", Lang::Ja, 1200, &none, None, true, false);
    assert_eq!(v.state, FieldState::Skipped);
}
