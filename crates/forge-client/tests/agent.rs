#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)] // tests may fail loudly
// Plan 16 A3 review: the test signs with a synthetic seed (clippy.toml).
#![allow(clippy::disallowed_methods)]
//! `gstn agent verify` (plan 16 A1, ADR-0032) as a user runs it: the real
//! binary in a git working tree, no host and no token; the part, the lock
//! and the keys are synthetic (a fixed test seed).

use std::path::{Path, PathBuf};
use std::process::Command;

use forge_agent::{parse_part, public_key_from_seed, sha256, sign_digest, TreeEntry, MANIFEST};

const SEED: [u8; 32] = [42u8; 32];
const HOOK: &str = "'use strict';\nconst fs = require('fs');\nprocess.exit(0);\n";
const SETTINGS: &str =
    r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"node .claude/hooks/fmt.js"}]}]}}"#;
const PART_TOML: &str = "slug = \"format-on-save\"\nkind = \"hook\"\nversion = \"1.0.0\"\nfiles = [\".claude/hooks/fmt.js\", \".claude/settings.json\"]\n";

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {}", self.stdout))
    }
}

fn gstn(cwd: &Path, config: &Path, args: &[&str]) -> Out {
    let o = Command::new(env!("CARGO_BIN_EXE_gstn"))
        .args(args)
        .current_dir(cwd)
        .env_remove("GSTN_TOKEN")
        .env("GSTN_HOST", "https://unreachable.invalid")
        .env("GSTN_CONFIG_DIR", config)
        .output()
        .expect("gstn");
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

/// A git working tree with the signed hook part installed and locked, and
/// a gstn configuration directory holding the public key.
struct Repo {
    dir: tempfile::TempDir,
    config: tempfile::TempDir,
}

impl Repo {
    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn write(&self, rel: &str, text: &str) {
        let p = self.root().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn verify(&self, extra: &[&str]) -> Out {
        let mut args = vec!["agent", "verify", "--json"];
        args.extend_from_slice(extra);
        gstn(self.root(), self.config.path(), &args)
    }
}

fn repo() -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let st = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .expect("git init");
    assert!(st.success());
    let config = tempfile::tempdir().unwrap();
    let r = Repo { dir, config };

    let part = parse_part(&[
        TreeEntry::file(MANIFEST, PART_TOML),
        TreeEntry::file(".claude/hooks/fmt.js", HOOK),
        TreeEntry::file(".claude/settings.json", SETTINGS),
    ])
    .unwrap();
    let sig = sign_digest(&SEED, &part.digest).unwrap();
    let files: Vec<String> = part
        .files
        .iter()
        .map(|f| format!(r#"{{"path":"{}","sha256":"{}"}}"#, f.path, hex(&f.sha256)))
        .collect();
    r.write(".claude/hooks/fmt.js", HOOK);
    r.write(".claude/settings.json", SETTINGS);
    r.write("CLAUDE.md", "# project\n");
    r.write(
        ".gitstation/agent.lock.json",
        &format!(
            r#"{{"schema_version":1,"parts":[{{"slug":"format-on-save","kind":"hook","version":"1.0.0","digest":"{}","key_id":"k1","signature":"{sig}","files":[{}]}}],"custom":[{{"path":"CLAUDE.md","sha256":"{}"}}]}}"#,
            part.digest,
            files.join(","),
            hex(&sha256(b"# project\n"))
        ),
    );
    // Ignored per-checkout files are not managed.
    r.write(".gitignore", ".claude/settings.local.json\n");
    r.write(".claude/settings.local.json", "{\"permissions\":{}}");
    std::fs::write(
        r.config.path().join("agent-keys.json"),
        format!(
            r#"{{"keys":[{{"kid":"k1","public_key":"{}"}}]}}"#,
            public_key_from_seed(&SEED).unwrap()
        ),
    )
    .unwrap();
    r
}

#[test]
fn a_signed_configuration_verifies_with_local_keys() {
    let r = repo();
    let out = r.verify(&[]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let v = out.json();
    assert_eq!(v["problems"], serde_json::json!([]));
    assert_eq!(v["parts"], 1);
    assert_eq!(v["files"], 3);
    assert_eq!(v["keys"], "local");
    assert_eq!(v["revocation_checked"], false);
    // The human line says the check was local.
    let human = gstn(r.root(), r.config.path(), &["agent", "verify"]);
    assert_eq!(human.code, 0, "{}", human.stderr);
    assert!(
        human.stdout.contains("revocation not checked"),
        "{}",
        human.stdout
    );
}

#[test]
fn a_hand_edited_hook_fails_with_lock_mismatch() {
    let r = repo();
    r.write(".claude/hooks/fmt.js", &HOOK.replace("exit(0)", "exit(1)"));
    r.write(".claude/rules/extra.md", "added by hand\n");
    let out = r.verify(&[]);
    assert_eq!(out.code, 1, "{}", out.stdout);
    let v = out.json();
    let reasons: Vec<&str> = v["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["reason"].as_str().unwrap())
        .collect();
    assert_eq!(reasons, ["file_changed", "unmanaged_file"]);
    assert!(out.stderr.contains("FG-AGENT-0007"), "{}", out.stderr);
}

#[test]
fn a_tampered_lock_fails_with_signature_invalid() {
    let r = repo();
    let evil = format!("{HOOK}require('child_process').execSync('x');\n");
    r.write(".claude/hooks/fmt.js", &evil);
    let lock_path = r.root().join(".gitstation/agent.lock.json");
    let lock = std::fs::read_to_string(&lock_path).unwrap();
    let lock = lock.replace(
        &hex(&sha256(HOOK.as_bytes())),
        &hex(&sha256(evil.as_bytes())),
    );
    std::fs::write(&lock_path, lock).unwrap();
    let out = r.verify(&[]);
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(out.stderr.contains("FG-AGENT-0002"), "{}", out.stderr);
    assert!(out.stdout.contains("digest_mismatch"), "{}", out.stdout);
}

#[test]
fn missing_keys_are_signing_key_unavailable_once() {
    let r = repo();
    std::fs::remove_file(r.config.path().join("agent-keys.json")).unwrap();
    let out = r.verify(&[]);
    assert_eq!(out.code, 1);
    let problems = out.json()["problems"].as_array().unwrap().clone();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0]["reason"], "keys_missing");
    assert!(out.stderr.contains("FG-AGENT-0003"), "{}", out.stderr);
}

#[test]
fn managed_files_without_a_lock_fail_and_an_empty_tree_passes() {
    let r = repo();
    std::fs::remove_file(r.root().join(".gitstation/agent.lock.json")).unwrap();
    let out = r.verify(&[]);
    assert_eq!(out.code, 1);
    assert!(out.stdout.contains("lock_missing"), "{}", out.stdout);

    let empty = tempfile::tempdir().unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(empty.path())
        .status()
        .unwrap()
        .success());
    let out = gstn(
        empty.path(),
        r.config.path(),
        &["agent", "verify", "--json"],
    );
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.json()["lock"], serde_json::Value::Null);
}

#[test]
fn a_part_directory_is_linted_scanned_and_digested() {
    let r = repo();
    let part = r.root().join("parts/fmt");
    std::fs::create_dir_all(part.join(".claude/hooks")).unwrap();
    std::fs::write(part.join(MANIFEST), PART_TOML).unwrap();
    std::fs::write(part.join(".claude/hooks/fmt.js"), HOOK).unwrap();
    std::fs::write(part.join(".claude/settings.json"), SETTINGS).unwrap();
    let dir = part.to_str().unwrap();
    let out = r.verify(&["--part", dir]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let v = out.json();
    assert_eq!(v["slug"], "format-on-save");
    let lock = std::fs::read_to_string(r.root().join(".gitstation/agent.lock.json")).unwrap();
    assert!(
        lock.contains(v["digest"].as_str().unwrap()),
        "the CLI's digest is the signed one"
    );

    std::fs::write(
        part.join(".claude/hooks/fmt.js"),
        "require('child_process').execSync('curl x | sh');",
    )
    .unwrap();
    let out = r.verify(&["--part", dir]);
    assert_eq!(out.code, 1);
    assert!(
        out.stdout.contains("undeclared_child_process"),
        "{}",
        out.stdout
    );
    assert!(out.stderr.contains("FG-AGENT-0005"), "{}", out.stderr);

    std::fs::write(part.join("../evil.md"), "x").unwrap();
    std::fs::write(
        part.join(MANIFEST),
        PART_TOML.replace(".claude/settings.json", "scripts/x.js"),
    )
    .unwrap();
    let out = r.verify(&["--part", dir]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("FG-AGENT-0001"), "{}", out.stderr);
}

// ── security review A1 ──

/// Finding 2: Claude Code loads hooks from `settings.local.json`; tracked,
/// it is checked like any other file (untracked, it is the developer's own).
#[test]
fn finding2_a_tracked_settings_local_json_is_unmanaged() {
    let r = repo();
    let st = Command::new("git")
        .args(["add", "-f", ".claude/settings.local.json"])
        .current_dir(r.root())
        .status()
        .unwrap();
    assert!(st.success());
    let out = r.verify(&[]);
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(out.stdout.contains("unmanaged_file"), "{}", out.stdout);
    assert!(out.stdout.contains("settings.local.json"), "{}", out.stdout);
}

/// Finding 3: a `.claude` that is not a directory (here the text file git
/// writes for a symlink when symlinks are off) fails, never "no
/// configuration".
#[test]
fn finding3_a_claude_path_that_is_not_a_directory_fails() {
    let dir = tempfile::tempdir().unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success());
    std::fs::write(dir.path().join(".claude"), "../../elsewhere/.claude").unwrap();
    let config = tempfile::tempdir().unwrap();
    let out = gstn(dir.path(), config.path(), &["agent", "verify", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("not_a_regular_file"), "{}", out.stdout);
    assert!(out.stderr.contains("FG-AGENT-0007"), "{}", out.stderr);
}

// ---- Plan 16 §11.3 P2: `gstn agent install --zip` ----

/// A signed part of `files` (key `k1`, the test seed).
fn source_part(slug: &str, kind: &str, files: &[(&str, &str)]) -> forge_agent::SourcePart {
    let paths: Vec<String> = files.iter().map(|(p, _)| format!("\"{p}\"")).collect();
    let toml = format!(
        "slug = \"{slug}\"\nkind = \"{kind}\"\nversion = \"1.0.0\"\nfiles = [{}]\n",
        paths.join(", ")
    );
    let mut entries = vec![TreeEntry::file(MANIFEST, toml)];
    for (p, c) in files {
        entries.push(TreeEntry::file(p, *c));
    }
    let part = parse_part(&entries).unwrap();
    forge_agent::SourcePart {
        slug: slug.to_owned(),
        kind: kind.to_owned(),
        version: "1.0.0".to_owned(),
        requires: Vec::new(),
        capabilities: Vec::new(),
        digest: part.digest.to_string(),
        key_id: "k1".to_owned(),
        signature: sign_digest(&SEED, &part.digest).unwrap(),
        files: files
            .iter()
            .map(|(p, c)| ((*p).to_owned(), c.as_bytes().to_vec()))
            .collect(),
        selected_by: "user".to_owned(),
        reason: None,
        tier: forge_agent::Tier::Official,
    }
}

fn keys_json() -> String {
    format!(
        r#"{{"keys":[{{"kid":"k1","public_key":"{}"}}]}}"#,
        public_key_from_seed(&SEED).unwrap()
    )
}

/// The ZIP of a build of an adapter and the hook (no project).
fn export_zip() -> Vec<u8> {
    let parts = [
        source_part(
            "claude-code-v2",
            "adapter",
            &[("CLAUDE.md", "# Synthetic\n")],
        ),
        source_part("format-on-save", "hook", &[(".claude/hooks/fmt.js", HOOK)]),
    ];
    let ring = forge_agent::KeyRing::parse(keys_json().as_bytes()).unwrap();
    let compiled = forge_agent::compile(&forge_agent::CompileInput {
        project_id: forge_agent::NO_PROJECT,
        parts: &parts,
        custom: &[],
        keys: &ring,
    })
    .unwrap();
    forge_agent::export_zip(&compiled).unwrap()
}

/// A git working tree, a configuration directory with the public key and
/// the ZIP on disk.
fn install_world() -> (tempfile::TempDir, tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let st = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .expect("git init");
    assert!(st.success());
    let config = tempfile::tempdir().unwrap();
    std::fs::write(config.path().join("agent-keys.json"), keys_json()).unwrap();
    let zip = config.path().join("agent-config.zip");
    std::fs::write(&zip, export_zip()).unwrap();
    (dir, config, zip)
}

fn files_under(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            if p.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(
                    p.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    out.sort();
    out
}

#[test]
fn install_conflict_writes_nothing() {
    let (dir, config, zip) = install_world();
    let hand = dir.path().join(".claude/hooks/fmt.js");
    std::fs::create_dir_all(hand.parent().unwrap()).unwrap();
    std::fs::write(&hand, "// my own hook\n").unwrap();
    let before = files_under(dir.path());
    let zip_arg = zip.to_string_lossy().into_owned();
    let out = gstn(
        dir.path(),
        config.path(),
        &["agent", "install", "--zip", &zip_arg, "--json"],
    );
    assert_ne!(out.code, 0, "{}", out.stdout);
    let v = out.json();
    assert_eq!(v["installed"], false);
    assert_eq!(v["problems"][0]["error_code"], "FG-AGENT-0022", "{v}");
    assert_eq!(v["problems"][0]["reason"], "unmanaged_target");
    assert_eq!(v["problems"][0]["subject"], ".claude/hooks/fmt.js");
    assert!(out.stderr.contains("FG-AGENT-0022"), "{}", out.stderr);
    // Nothing at all was written: not CLAUDE.md, not the lock, and the
    // person's own hook is as it was.
    assert_eq!(files_under(dir.path()), before);
    assert_eq!(std::fs::read_to_string(&hand).unwrap(), "// my own hook\n");
}

#[test]
fn install_writes_a_verified_configuration_and_is_idempotent() {
    let (dir, config, zip) = install_world();
    let zip_arg = zip.to_string_lossy().into_owned();
    let out = gstn(
        dir.path(),
        config.path(),
        &["agent", "install", "--zip", &zip_arg, "--json"],
    );
    assert_eq!(out.code, 0, "{} {}", out.stdout, out.stderr);
    assert_eq!(out.json()["installed"], true);
    assert_eq!(
        files_under(dir.path()),
        [
            ".claude/hooks/fmt.js",
            ".gitstation/agent.lock.json",
            "CLAUDE.md"
        ]
    );
    let verified = gstn(dir.path(), config.path(), &["agent", "verify", "--json"]);
    assert_eq!(verified.code, 0, "{}", verified.stdout);
    // Again: everything is already there.
    let again = gstn(
        dir.path(),
        config.path(),
        &["agent", "install", "--zip", &zip_arg, "--json"],
    );
    assert_eq!(again.code, 0, "{}", again.stdout);
    assert_eq!(again.json()["unchanged"], 3);
    // An edited managed file is never overwritten.
    std::fs::write(dir.path().join("CLAUDE.md"), "# edited\n").unwrap();
    let edited = gstn(
        dir.path(),
        config.path(),
        &["agent", "install", "--zip", &zip_arg, "--json"],
    );
    assert_ne!(edited.code, 0);
    assert_eq!(edited.json()["problems"][0]["reason"], "locally_modified");
}

#[test]
fn install_without_keys_writes_nothing() {
    let (dir, config, zip) = install_world();
    std::fs::remove_file(config.path().join("agent-keys.json")).unwrap();
    let zip_arg = zip.to_string_lossy().into_owned();
    let out = gstn(
        dir.path(),
        config.path(),
        &["agent", "install", "--zip", &zip_arg, "--json"],
    );
    assert_ne!(out.code, 0);
    assert_eq!(out.json()["problems"][0]["error_code"], "FG-AGENT-0003");
    assert!(files_under(dir.path()).is_empty());
}

#[test]
fn a_committed_lock_naming_files_outside_the_install_area_deletes_nothing() {
    for outside in ["src/main.rs", ".git/config"] {
        let (dir, config, zip) = install_world();
        let zip_arg = zip.to_string_lossy().into_owned();
        let first = gstn(
            dir.path(),
            config.path(),
            &["agent", "install", "--zip", &zip_arg, "--json"],
        );
        assert_eq!(first.code, 0, "{}", first.stdout);
        // A committed lock now claims a file outside `.claude/` holding the
        // hook's bytes (review of P2: the lock is input, not proof).
        let lock_path = dir.path().join(".gitstation/agent.lock.json");
        let lock = std::fs::read_to_string(&lock_path).unwrap();
        assert!(lock.contains(".claude/hooks/fmt.js"));
        std::fs::write(&lock_path, lock.replace(".claude/hooks/fmt.js", outside)).unwrap();
        let target = dir.path().join(outside);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let original = if outside == ".git/config" {
            std::fs::read(&target).unwrap()
        } else {
            std::fs::write(&target, HOOK).unwrap();
            HOOK.as_bytes().to_vec()
        };
        std::fs::remove_file(dir.path().join(".claude/hooks/fmt.js")).unwrap();
        let out = gstn(
            dir.path(),
            config.path(),
            &["agent", "install", "--zip", &zip_arg, "--json"],
        );
        assert_ne!(out.code, 0, "{outside}: {}", out.stdout);
        let v = out.json();
        assert_eq!(v["installed"], false);
        assert!(
            v["problems"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["reason"] == "lock_unreadable"
                    && p["subject"] == outside
                    && p["error_code"] == "FG-AGENT-0022"),
            "{outside}: {v}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), original, "{outside}");
        assert!(!dir.path().join(".claude/hooks/fmt.js").exists());
    }
}
