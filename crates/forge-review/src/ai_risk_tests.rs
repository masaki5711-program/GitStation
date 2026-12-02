#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly

use forge_git::browse::{DiffFile, DiffStatus, PatchOmitted};

use super::*;

fn changed(path: &str, patch: Option<&str>) -> DiffFile {
    DiffFile {
        status: DiffStatus::Modified,
        old_path: Some(path.to_owned()),
        new_path: Some(path.to_owned()),
        old_mode: "100644".to_owned(),
        new_mode: "100644".to_owned(),
        old_oid: "1".repeat(40),
        new_oid: "2".repeat(40),
        similarity: None,
        binary: false,
        patch: patch.map(str::to_owned),
        omitted: None,
    }
}

#[test]
fn only_readable_source_files_are_given() {
    let mut binary = changed("img/logo.png", None);
    binary.binary = true;
    let mut capped = changed("src/big.rs", None);
    capped.omitted = Some(PatchOmitted::NotUtf8);
    let diff = Diff {
        files: vec![
            changed("src/users.rs", Some("@@ -1 +1 @@\n+let email = u.email;\n")),
            changed("Cargo.lock", Some("@@ -1 +1 @@\n+x\n")),
            changed(".env", Some("@@ -1 +1 @@\n+K=v\n")),
            changed("docs/spec/pay.md", Some("@@ -1 +1 @@\n+給与\n")),
            changed("src/mode_only.rs", Some("")),
            binary,
            capped,
        ],
        truncated: false,
    };
    let given = risk_files(&diff, |p| p.starts_with("docs/spec/"));
    let paths: Vec<&str> = given.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["src/users.rs", "docs/spec/pay.md"]);
    assert!(!given.files[0].confidential);
    assert!(given.files[1].confidential);
    assert_eq!(given.excluded, 4);
}

#[test]
fn every_outcome_but_assessed_says_why_there_is_no_level() {
    assert_eq!(outcome_note(RiskOutcome::Assessed, false), None);
    assert_eq!(outcome_note(RiskOutcome::Assessed, true), Some(PARTIAL_JA));
    assert_eq!(
        outcome_note(RiskOutcome::Unavailable, true),
        Some("AI 未評価")
    );
    assert!(outcome_note(RiskOutcome::Refused, false).is_some());
    assert!(outcome_note(RiskOutcome::Empty, false).is_some());
}
