#![allow(clippy::expect_used, clippy::panic)] // tests may fail loudly (rust/testing.md)
//! forge-db's `*_decided` commands take any `decide` closure, so a caller
//! could pass `|_| Ok(())` and skip the in-transaction decision. Only
//! forge-hosting calls them (with `Authorized::reconfirm`); forge-db's own
//! tests exercise them. Any other caller in the workspace fails here (M1
//! phase 8b MR7a review, MEDIUM-3). forge-db cannot require a forge-auth
//! type (it sits below forge-auth), so this is the guard.

use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The one listed exception (plan 16 §11.2 P1): the browser part author
/// creates the caller's private `<login>/agent-parts` project inside
/// forge-marketplace, which may not depend on forge-hosting (feature crates
/// never depend on each other). It may call only the project create command,
/// and its closure must decide again with `Authorized::reconfirm`.
fn reconfirmed_exception(krate: &str, file: &Path, text: &str, hits: &[&String]) -> bool {
    let create = format!("{}{}{}", "create", "_decided", "(");
    krate == "forge-marketplace"
        && file.ends_with(Path::new("src").join("authoring.rs"))
        && hits.iter().all(|h| **h == create)
        && text.contains(".reconfirm(")
}

#[test]
fn only_forge_hosting_calls_the_decided_commands() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    // The commands' names, assembled so this file does not match itself.
    let needles: Vec<String> = [
        "create",
        "update",
        "change_visibility",
        // M1 phase 8b MR8: members and protected refs
        "add_member",
        "change_member",
        "remove_member",
        "change",
        "delete",
        // D5 MR2: moves, renames and tombstone releases
        "move",
        "rename",
        "release",
        // D5 MR3: deletion and restore
        "restore",
        // M3 R6: a protection rule's merge rule
        "put_merge_rule",
        "remove_merge_rule",
        // M3 I1a: a project's integration binding
        "bind",
        "unbind",
        // M3 X3: a repository's bindings
        "bind_as",
        "unbind_binding",
        "update_binding",
    ]
    .iter()
    .map(|c| format!("{c}{}{}", "_decided", "("))
    .collect();
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(&crates).expect("crates/") {
        let dir = entry.expect("entry").path();
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_owned();
        if name == "forge-db" || name == "forge-hosting" {
            continue;
        }
        let mut files = Vec::new();
        rust_files(&dir, &mut files);
        for file in files {
            let text = std::fs::read_to_string(&file).expect("read");
            let hits: Vec<&String> = needles
                .iter()
                .filter(|n| text.contains(n.as_str()))
                .collect();
            if hits.is_empty() || reconfirmed_exception(&name, &file, &text, &hits) {
                continue;
            }
            offenders.push(file.display().to_string());
        }
    }
    assert!(
        offenders.is_empty(),
        "callers outside forge-hosting: {offenders:?}"
    );
}

/// M2 MR4 (ADR-0021 §4): `forge_db::identities::login_decided` takes the
/// sign-in's admission as a closure; only forge-oidc calls it (with
/// `authorize(SessionCreate)`).
#[test]
fn only_forge_oidc_calls_the_login_decision() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let needle = format!("{}{}{}", "login", "_decided", "(");
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(&crates).expect("crates/") {
        let dir = entry.expect("entry").path();
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_owned();
        if name == "forge-db" || name == "forge-oidc" {
            continue;
        }
        let mut files = Vec::new();
        rust_files(&dir, &mut files);
        for file in files {
            let text = std::fs::read_to_string(&file).expect("read");
            if text.contains(needle.as_str()) {
                offenders.push(file.display().to_string());
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "callers outside forge-oidc: {offenders:?}"
    );
}
