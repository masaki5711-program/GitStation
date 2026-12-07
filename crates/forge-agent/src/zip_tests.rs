#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // tests may fail loudly
// Plan 16 A3 review: tests sign with a synthetic seed (clippy.toml).
#![allow(clippy::disallowed_methods)]
//! Plan 16 §11.3 P2: the export ZIP is the same bytes for the same build,
//! its reader takes exactly what the writer makes, and an install is
//! planned as a whole — a conflict writes nothing.

use std::collections::BTreeMap;

use forge_errors::ErrorCode;

use crate::*;

const SEED: [u8; 32] = [7u8; 32];

fn keys() -> KeyRing {
    let public = public_key_from_seed(&SEED).unwrap();
    KeyRing::parse(format!(r#"{{"keys":[{{"kid":"1","public_key":"{public}"}}]}}"#).as_bytes())
        .unwrap()
}

fn part(slug: &str, kind: &str, requires: &[&str], files: &[(&str, &str)]) -> SourcePart {
    let list = |items: &[&str]| {
        items
            .iter()
            .map(|i| format!("\"{i}\""))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let paths: Vec<&str> = files.iter().map(|(p, _)| *p).collect();
    let manifest = format!(
        "slug = \"{slug}\"\nkind = \"{kind}\"\nversion = \"1.0.0\"\nrequires = [{}]\nfiles = [{}]\n",
        list(requires),
        list(&paths)
    );
    let mut entries = vec![TreeEntry::file(MANIFEST, manifest)];
    for (p, c) in files {
        entries.push(TreeEntry::file(p, *c));
    }
    let parsed = parse_part(&entries).unwrap();
    SourcePart {
        slug: slug.to_owned(),
        kind: kind.to_owned(),
        version: "1.0.0".to_owned(),
        requires: requires.iter().map(|r| (*r).to_owned()).collect(),
        capabilities: Vec::new(),
        digest: parsed.digest.to_string(),
        key_id: "1".to_owned(),
        signature: sign_digest(&SEED, &parsed.digest).unwrap(),
        files: files
            .iter()
            .map(|(p, c)| ((*p).to_owned(), c.as_bytes().to_vec()))
            .collect(),
        selected_by: "user".to_owned(),
        reason: None,
        tier: Tier::Official,
    }
}

fn parts() -> Vec<SourcePart> {
    vec![
        part(
            "claude-code-v2",
            "adapter",
            &[],
            &[
                ("CLAUDE.md", "# Synthetic\n"),
                (".claude/settings.json", r#"{"model":"opus"}"#),
            ],
        ),
        part(
            "review-skill",
            "skill",
            &[],
            &[(".claude/skills/review/SKILL.md", "# Review\n")],
        ),
    ]
}

fn build(parts: &[SourcePart], project: i64) -> Compiled {
    compile(&CompileInput {
        project_id: project,
        parts,
        custom: &[],
        keys: &keys(),
    })
    .unwrap()
}

#[test]
fn crc32_is_the_ieee_check_value() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32(b""), 0);
}

#[test]
fn export_zip_is_deterministic_bytes() {
    let mut reversed = parts();
    reversed.reverse();
    let a = export_zip(&build(&parts(), NO_PROJECT)).unwrap();
    let b = export_zip(&build(&reversed, NO_PROJECT)).unwrap();
    assert_eq!(a, b, "the same build is the same bytes");
    // Fixed time, date and mode in every entry; entries in path order.
    let files = read_export_zip(&a).unwrap();
    let paths: Vec<&str> = files.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            ".claude/settings.json",
            ".claude/skills/review/SKILL.md",
            ".gitstation/agent.lock.json",
            "CLAUDE.md",
        ]
    );
    let first_local_time = u16::from_le_bytes([a[10], a[11]]);
    let first_local_date = u16::from_le_bytes([a[12], a[13]]);
    assert_eq!((first_local_time, first_local_date), (0, 0x21));
    // The project-less build's lock has no project_id.
    let lock = String::from_utf8(files[LOCK_PATH].clone()).unwrap();
    assert!(!lock.contains("project_id"), "{lock}");
    assert!(build(&parts(), 7)
        .lock
        .windows(10)
        .any(|w| w == b"project_id"));
}

#[test]
fn the_reader_refuses_what_the_writer_never_makes() {
    let good = export_zip(&build(&parts(), NO_PROJECT)).unwrap();
    // One byte of content changed: the CRC no longer holds.
    let mut flipped = good.clone();
    flipped[30 + ".claude/settings.json".len()] ^= 1;
    let p = read_export_zip(&flipped).unwrap_err();
    assert_eq!(p.code, ErrorCode::AgentLockMismatch);
    assert_eq!(p.reason, "export_invalid");
    // A comment after the end record, a truncated archive.
    let mut commented = good.clone();
    commented.extend_from_slice(b"x");
    assert!(read_export_zip(&commented).is_err());
    assert!(read_export_zip(&good[..good.len() - 1]).is_err());
    // A path outside the managed area, and no lock at all.
    let mut outside = BTreeMap::new();
    outside.insert(LOCK_PATH.to_owned(), b"{}".to_vec());
    outside.insert("scripts/run.sh".to_owned(), b"echo".to_vec());
    let p = read_export_zip(&write_zip(&outside).unwrap()).unwrap_err();
    assert_eq!(p.code, ErrorCode::PartManifestInvalid);
    let mut lockless = BTreeMap::new();
    lockless.insert("CLAUDE.md".to_owned(), b"# x\n".to_vec());
    let p = read_export_zip(&write_zip(&lockless).unwrap()).unwrap_err();
    assert_eq!(p.subject.as_deref(), Some("lock_missing"));
    // Two spellings of one file.
    let mut twice = BTreeMap::new();
    twice.insert(LOCK_PATH.to_owned(), b"{}".to_vec());
    twice.insert(".claude/a.md".to_owned(), b"a".to_vec());
    twice.insert(".claude/A.md".to_owned(), b"b".to_vec());
    assert!(read_export_zip(&write_zip(&twice).unwrap()).is_err());
}

fn export_files() -> BTreeMap<String, Vec<u8>> {
    build(&parts(), NO_PROJECT).written()
}

#[test]
fn install_into_an_empty_tree_writes_everything() {
    let plan = plan_install(&export_files(), &BTreeMap::new()).unwrap();
    assert_eq!(plan.writes.len(), 4);
    assert!(plan.removes.is_empty());
}

#[test]
fn install_conflict_on_an_unmanaged_file_refuses_the_whole_plan() {
    let mut present = BTreeMap::new();
    present.insert("CLAUDE.md".to_owned(), b"# mine\n".to_vec());
    let problems = plan_install(&export_files(), &present).unwrap_err();
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].code, ErrorCode::InstallTargetConflict);
    assert_eq!(problems[0].reason, "unmanaged_target");
    // A file that already holds the export's bytes is no conflict.
    let mut same = BTreeMap::new();
    same.insert("CLAUDE.md".to_owned(), b"# Synthetic\n".to_vec());
    let plan = plan_install(&export_files(), &same).unwrap();
    assert_eq!(plan.unchanged, 1);
    assert_eq!(plan.writes.len(), 3);
}

#[test]
fn install_over_its_own_lock_replaces_and_removes_unchanged_files() {
    // The tree an earlier install of a different build left.
    let old = build(
        &[
            parts()[0].clone(),
            part(
                "old-skill",
                "skill",
                &[],
                &[(".claude/skills/old/SKILL.md", "# Old\n")],
            ),
        ],
        NO_PROJECT,
    );
    let present = old.written();
    let plan = plan_install(&export_files(), &present).unwrap();
    assert_eq!(plan.removes, [".claude/skills/old/SKILL.md"]);
    let written: Vec<&str> = plan.writes.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(
        written,
        [
            ".claude/skills/review/SKILL.md",
            ".gitstation/agent.lock.json"
        ]
    );
    // A managed file edited by hand is a conflict, even one the export drops.
    let mut edited = old.written();
    edited.insert(
        ".claude/skills/old/SKILL.md".to_owned(),
        b"# mine\n".to_vec(),
    );
    let problems = plan_install(&export_files(), &edited).unwrap_err();
    assert_eq!(problems[0].reason, "locally_modified");
    // A lock that does not parse manages nothing.
    let mut broken = old.written();
    broken.insert(LOCK_PATH.to_owned(), b"not json".to_vec());
    let problems = plan_install(&export_files(), &broken).unwrap_err();
    assert!(problems.iter().any(|p| p.reason == "lock_unreadable"));
}

/// The old build's tree with one lock entry rewritten (review of P2: a
/// committed lock is input, not proof).
fn tampered_lock(from: &str, to: &str) -> BTreeMap<String, Vec<u8>> {
    let old = build(
        &[
            parts()[0].clone(),
            part(
                "old-skill",
                "skill",
                &[],
                &[(".claude/skills/old/SKILL.md", "# Old\n")],
            ),
        ],
        NO_PROJECT,
    );
    let mut present = old.written();
    let lock = String::from_utf8(present[LOCK_PATH].clone()).unwrap();
    assert!(lock.contains(from), "{lock}");
    present.insert(LOCK_PATH.to_owned(), lock.replace(from, to).into_bytes());
    present
}

#[test]
fn a_lock_entry_outside_the_install_area_is_never_removed() {
    for outside in ["src/main.rs", ".git/config", "scripts/run.sh"] {
        let mut present = tampered_lock(".claude/skills/old/SKILL.md", outside);
        present.remove(".claude/skills/old/SKILL.md");
        present.insert(outside.to_owned(), b"# Old\n".to_vec());
        let problems = plan_install(&export_files(), &present).unwrap_err();
        assert!(
            problems
                .iter()
                .any(|p| p.code == ErrorCode::InstallTargetConflict
                    && p.reason == "lock_unreadable"
                    && p.subject.as_deref() == Some(outside)),
            "{outside}: {problems:?}"
        );
    }
}

#[test]
fn a_lock_entry_whose_digest_cannot_be_checked_is_a_conflict() {
    let old = tampered_lock(".claude/skills/old/SKILL.md", ".claude/skills/old/SKILL.md");
    let lock = String::from_utf8(old[LOCK_PATH].clone()).unwrap();
    let hex = sha256(b"# Old\n")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    assert!(lock.contains(&hex), "{lock}");
    let mut present = old.clone();
    present.insert(
        LOCK_PATH.to_owned(),
        lock.replace(&hex, &"z".repeat(64)).into_bytes(),
    );
    let problems = plan_install(&export_files(), &present).unwrap_err();
    assert!(
        problems.iter().any(|p| p.reason == "lock_unreadable"
            && p.subject.as_deref() == Some(".claude/skills/old/SKILL.md")),
        "{problems:?}"
    );
}

#[test]
fn windows_reserved_names_are_not_install_paths() {
    for bad in [
        ".claude/con",
        ".claude/CON.md",
        ".claude/skills/nul/SKILL.md",
        ".claude/Aux.json",
        ".claude/prn.txt",
        ".claude/com1",
        ".claude/LPT9.md",
        ".claude/com¹.md",
        ".claude/conin$",
        ".claude/CONOUT$.md",
        ".claude/nul .md",
        ".claude/con .json",
        ".claude/aux..md",
    ] {
        assert!(check_install_path(bad).is_err(), "{bad}");
    }
    for good in [
        ".claude/console.md",
        ".claude/com10.md",
        ".claude/auxiliary/a.md",
    ] {
        assert_eq!(check_install_path(good), Ok(()), "{good}");
    }
}
