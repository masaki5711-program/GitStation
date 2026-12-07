//! `gstn agent export|install` (plan 16 §10.2, §11.3 P2, ADR-0032
//! Amendment 2026-12-07 P2): an agent configuration as a ZIP, and its
//! install into a working tree.
//!
//! - `export --output FILE` with `--model ID[@VERSION]` (one of your saved
//!   agent models; `GET …/user/agent-models/{id}/versions/{v}/export.zip`),
//!   `--base slug@version [--slot NAME=REQUIRE …] [--add REQUIRE …]` or
//!   `--select slug@version …` (`POST /api/v1/agent-builder/export.zip`):
//!   the server's deterministic ZIP, read back and checked
//!   (`forge_agent::read_export_zip`) before the file is created; an
//!   existing file is never overwritten.
//! - `install (--model ID[@VERSION] | --zip FILE) [--dir DIR] [--keys
//!   FILE]`: everything is decided before anything is written —
//!   1. the ZIP is read strictly (paths, CRC, the lock present);
//!   2. the export's lock is verified against its own files with the local
//!      public keys (`verify_lock`: every part's digest and Ed25519
//!      signature, every file's SHA-256) — any problem fails with its code;
//!   3. the working tree's files at the export's targets and at the current
//!      lock's paths are read (a symlink or other non-regular file, or a
//!      symlinked directory on the way, is `not_a_regular_file`);
//!   4. `forge_agent::plan_install`: a target the current lock does not
//!      manage, or one edited since it was installed, is `FG-AGENT-0022`
//!      and **nothing is written**.
//!
//!   Then the files are written (each through a temporary file and a
//!   rename in its directory), the dropped part files removed, and the lock
//!   written last — an interrupted install leaves the old lock, and the
//!   next `gstn agent verify` names what changed.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use forge_agent::{
    plan_install, read_export_zip, verify_lock, Lock, Problem, LOCK_PATH, MAX_EXPORT_BYTES,
};
use forge_errors::ErrorCode;
use serde_json::{json, Value};

use crate::agent::{input, load_keys, problem_json, read_small, report};
use crate::app::{emit, EnvFn, Io};
use crate::cli::Cli;
use crate::error::{ClientError, Result};
use crate::hosting::{call, client};
use crate::http::Method;

/// A ZIP download's bound.
const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const MODELS: &str = "/api/v1/user/agent-models";

/// Where `export` takes the configuration from.
#[derive(Debug, Clone, Copy)]
pub struct ExportFrom<'a> {
    pub model: Option<&'a str>,
    pub base: Option<&'a str>,
    pub slots: &'a [String],
    pub additions: &'a [String],
    pub select: &'a [String],
}

fn plain(w: &str, max: usize) -> bool {
    (1..=max).contains(&w.len())
        && w.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'.' | b'-'
                        | b'@'
                        | b'^'
                        | b'~'
                        | b'/'
                        | b'_'
                        | b'='
                        | b'<'
                        | b'>'
                        | b'*'
                        | b' '
                        | b','
                )
        })
}

/// `ID` or `ID@VERSION` (both positive decimals).
fn model_ref(s: &str) -> Result<(i64, Option<i64>)> {
    let positive = |t: &str| {
        t.parse::<i64>()
            .ok()
            .filter(|n| *n > 0 && t.bytes().all(|b| b.is_ascii_digit()))
    };
    let (id, version) = match s.split_once('@') {
        Some((id, v)) => (positive(id), Some(positive(v))),
        None => (positive(s), None),
    };
    match (id, version) {
        (Some(id), None) => Ok((id, None)),
        (Some(id), Some(Some(v))) => Ok((id, Some(v))),
        _ => Err(input("model_not_id_at_version")),
    }
}

/// The saved version's ZIP path (the newest version asked of the server
/// when none is named).
fn model_zip_path(c: &crate::http::ApiClient, model: &str) -> Result<String> {
    let (id, version) = model_ref(model)?;
    let version = match version {
        Some(v) => v,
        None => call(c, Method::Get, &format!("{MODELS}/{id}"), &[], None)?
            .get("latest_version")
            .and_then(Value::as_i64)
            .filter(|v| *v > 0)
            .ok_or_else(|| {
                ClientError::local(
                    ErrorCode::CliResponseInvalid,
                    "reason=latest_version_missing",
                )
            })?,
    };
    Ok(format!("{MODELS}/{id}/versions/{version}/export.zip"))
}

/// The builder's source of `--base`/`--slot`/`--add` or `--select`.
fn source(from: &ExportFrom<'_>) -> Result<Value> {
    if let Some(base) = from.base {
        if !plain(base, 200) {
            return Err(input("base_not_slug_at_version"));
        }
        let mut overrides = serde_json::Map::new();
        for s in from.slots {
            let Some((name, require)) = s.split_once('=') else {
                return Err(input("slot_not_name_eq_require"));
            };
            if !plain(name, 200) || (!require.is_empty() && !plain(require, 200)) {
                return Err(input("slot_not_name_eq_require"));
            }
            let choice = if require.is_empty() {
                Value::Null
            } else {
                Value::from(require)
            };
            if overrides.insert(name.to_owned(), choice).is_some() {
                return Err(input("slot_repeated"));
            }
        }
        for a in from.additions {
            if !plain(a, 200) {
                return Err(input("add_not_require"));
            }
        }
        return Ok(json!({"base": base, "overrides": overrides, "additions": from.additions}));
    }
    if from.select.is_empty() {
        return Err(input("export_source_missing"));
    }
    let mut items = Vec::with_capacity(from.select.len());
    for s in from.select {
        match s.split_once('@') {
            Some((slug, version)) if plain(slug, 64) && plain(version, 64) => {
                items.push(json!({"slug": slug, "version": version}));
            }
            _ => return Err(input("select_not_slug_at_version")),
        }
    }
    Ok(json!({ "selection": items }))
}

fn export_bytes(c: &crate::http::ApiClient, from: &ExportFrom<'_>) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let max = MAX_EXPORT_BYTES as u64;
    match from.model {
        Some(model) => {
            let path = model_zip_path(c, model)?;
            c.download_to(&path, None, &mut bytes, max, DOWNLOAD_TIMEOUT)?;
        }
        None => {
            let body = json!({ "source": source(from)? });
            c.download_post_to(
                "/api/v1/agent-builder/export.zip",
                &body,
                &mut bytes,
                max,
                DOWNLOAD_TIMEOUT,
            )?;
        }
    }
    Ok(bytes)
}

fn zip_problem(p: &Problem) -> ClientError {
    ClientError::local(
        p.code,
        format!(
            "reason={} subject={}",
            p.reason,
            p.subject.as_deref().unwrap_or("-")
        ),
    )
}

/// `gstn agent export` (module docs).
pub fn export(
    cli: &Cli,
    from: &ExportFrom<'_>,
    output: &Path,
    env: EnvFn<'_>,
    io: &mut Io<'_>,
) -> Result<()> {
    if from.model.is_none() {
        source(from)?;
    }
    let c = client(cli, env, io)?;
    let bytes = export_bytes(&c, from)?;
    let files = read_export_zip(&bytes).map_err(|p| zip_problem(&p))?;
    let lock = files
        .get(LOCK_PATH)
        .map(|b| Lock::parse(b))
        .transpose()
        .map_err(|p| zip_problem(&p))?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .map_err(|e| input(&format!("output_exists_or_unwritable kind={:?}", e.kind())))?;
    if let Err(e) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        drop(file);
        // Never leave a partial file behind.
        let left = std::fs::remove_file(output).is_err();
        let reason = if left {
            "partial_file_left"
        } else {
            "output_write"
        };
        return Err(input(&format!("{reason} kind={:?}", e.kind())));
    }
    let parts = lock.as_ref().map_or(0, |l| l.parts.len());
    let value = json!({
        "output": output.display().to_string(),
        "bytes": bytes.len(),
        "files": files.len(),
        "parts": parts,
    });
    emit(
        io,
        cli,
        value,
        &format!(
            "Wrote {} ({} file(s), {} part(s), {} bytes).",
            output.display(),
            files.len(),
            parts,
            bytes.len()
        ),
    )
}

/// `path` under `root`, every directory on the way a real directory (not a
/// symlink); `Ok(None)` when the file does not exist.
fn read_target(root: &Path, rel: &str) -> std::result::Result<Option<Vec<u8>>, Problem> {
    let irregular = || Problem {
        code: ErrorCode::InstallTargetConflict,
        reason: "not_a_regular_file",
        subject: Some(rel.to_owned()),
    };
    let mut at = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        at.push(part);
        let meta = match std::fs::symlink_metadata(&at) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(irregular()),
        };
        let last = i + 1 == parts.len();
        if (last && !meta.is_file()) || (!last && !meta.is_dir()) {
            return Err(irregular());
        }
    }
    match read_small(&at, MAX_EXPORT_BYTES, "agent_file") {
        Ok(b) => Ok(b),
        Err(_) => Err(irregular()),
    }
}

/// Write `bytes` at `rel` under `root` through a temporary file and a
/// rename in the same directory.
fn write_file(root: &Path, rel: &str, bytes: &[u8]) -> Result<()> {
    let full = root.join(rel);
    let failed = |what: &str, e: std::io::Error| {
        input(&format!("install_{what} kind={:?} path={rel}", e.kind()))
    };
    let dir = full.parent().ok_or_else(|| input("install_path_invalid"))?;
    std::fs::create_dir_all(dir).map_err(|e| failed("mkdir", e))?;
    let name = full
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| input("install_path_invalid"))?;
    let tmp = dir.join(format!(".{name}.gstn-install-{}", std::process::id()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes).and_then(|()| f.sync_all()));
    if let Err(e) = written {
        // The temporary file is ours; a failed cleanup is named.
        if tmp.exists() && std::fs::remove_file(&tmp).is_err() {
            return Err(input(&format!("install_temp_left path={rel}")));
        }
        return Err(failed("write", e));
    }
    std::fs::rename(&tmp, &full).map_err(|e| {
        if std::fs::remove_file(&tmp).is_err() {
            return input(&format!("install_temp_left path={rel}"));
        }
        failed("rename", e)
    })
}

/// Only plain relative paths (the ZIP reader checked them; checked again
/// before a path meets the file system).
fn safe_rel(rel: &str) -> bool {
    !rel.is_empty()
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// `gstn agent install` (module docs).
pub fn install(
    cli: &Cli,
    model: Option<&str>,
    zip: Option<&Path>,
    dir: Option<&Path>,
    keys: Option<&Path>,
    env: EnvFn<'_>,
    io: &mut Io<'_>,
) -> Result<()> {
    // 1. The ZIP, read strictly.
    let bytes = match (zip, model) {
        (Some(path), _) => {
            read_small(path, MAX_EXPORT_BYTES, "zip")?.ok_or_else(|| input("zip_missing"))?
        }
        (None, Some(model)) => {
            model_ref(model)?;
            let c = client(cli, env, io)?;
            export_bytes(
                &c,
                &ExportFrom {
                    model: Some(model),
                    base: None,
                    slots: &[],
                    additions: &[],
                    select: &[],
                },
            )?
        }
        (None, None) => return Err(input("install_source_missing")),
    };
    let export = read_export_zip(&bytes).map_err(|p| zip_problem(&p))?;
    let root: PathBuf = match dir {
        Some(d) => d.to_path_buf(),
        None => {
            let cwd = std::env::current_dir().map_err(|_| input("cwd_unreadable"))?;
            crate::doc::find_root(&cwd)?
        }
    };
    // 2. The export verified against its own files with the local keys.
    let lock_bytes = export
        .get(LOCK_PATH)
        .ok_or_else(|| input("export_lock_missing"))?;
    let lock = Lock::parse(lock_bytes).map_err(|p| zip_problem(&p))?;
    let ring = match load_keys(env, keys) {
        Ok(r) => r,
        Err(p) => {
            let value = json!({"installed": false, "problems": [problem_json(&p)]});
            return report(cli, io, value, &[p], "Nothing was installed.");
        }
    };
    let files: BTreeMap<String, Vec<u8>> = export
        .iter()
        .filter(|(p, _)| p.as_str() != LOCK_PATH)
        .map(|(p, b)| (p.clone(), b.clone())) // clone: the check reads its own tree
        .collect();
    let verified = verify_lock(&lock, &ring, &files);
    if !verified.problems.is_empty() {
        let value = json!({
            "installed": false,
            "problems": verified.problems.iter().map(problem_json).collect::<Vec<_>>(),
        });
        return report(cli, io, value, &verified.problems, "Nothing was installed.");
    }
    // 3. What is there now: the export's targets, the current lock and its
    //    paths.
    let mut present = BTreeMap::new();
    let mut problems = Vec::new();
    let current = match read_target(&root, LOCK_PATH) {
        Ok(b) => b,
        Err(p) => {
            problems.push(p);
            None
        }
    };
    let mut wanted: Vec<String> = export.keys().cloned().collect();
    if let Some(Ok(old)) = current.as_deref().map(Lock::parse) {
        wanted.extend(
            old.parts
                .iter()
                .flat_map(|p| p.files.iter().map(|f| f.path.clone())),
        );
    }
    if let Some(b) = current {
        present.insert(LOCK_PATH.to_owned(), b);
    }
    for rel in wanted {
        if rel == LOCK_PATH || present.contains_key(&rel) {
            continue;
        }
        if !safe_rel(&rel) {
            problems.push(Problem {
                code: ErrorCode::InstallTargetConflict,
                reason: "not_a_regular_file",
                subject: Some(rel),
            });
            continue;
        }
        match read_target(&root, &rel) {
            Ok(Some(b)) => {
                present.insert(rel, b);
            }
            Ok(None) => {}
            Err(p) => problems.push(p),
        }
    }
    // 4. The plan: every conflict refuses the whole install.
    let plan = match plan_install(&export, &present) {
        Ok(plan) if problems.is_empty() => plan,
        Ok(_) => {
            let value = json!({
                "installed": false,
                "problems": problems.iter().map(problem_json).collect::<Vec<_>>(),
            });
            return report(cli, io, value, &problems, "Nothing was installed.");
        }
        Err(conflicts) => {
            problems.extend(conflicts);
            let value = json!({
                "installed": false,
                "problems": problems.iter().map(problem_json).collect::<Vec<_>>(),
            });
            return report(cli, io, value, &problems, "Nothing was installed.");
        }
    };
    // The lock last.
    let (lock_write, writes): (Vec<_>, Vec<_>) =
        plan.writes.iter().partition(|(p, _)| p == LOCK_PATH);
    for (rel, bytes) in &writes {
        if !safe_rel(rel) {
            return Err(input("install_path_invalid"));
        }
        write_file(&root, rel, bytes)?;
    }
    for rel in &plan.removes {
        if !safe_rel(rel) {
            return Err(input("install_path_invalid"));
        }
        match std::fs::remove_file(root.join(rel)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(input(&format!(
                    "install_remove kind={:?} path={rel}",
                    e.kind()
                )))
            }
        }
    }
    for (rel, bytes) in &lock_write {
        write_file(&root, rel, bytes)?;
    }
    let value = json!({
        "installed": true,
        "root": root.display().to_string(),
        "parts": lock.parts.len(),
        "written": plan.writes.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
        "removed": plan.removes,
        "unchanged": plan.unchanged,
        "keys": "local",
        "problems": [],
    });
    report(
        cli,
        io,
        value,
        &[],
        &format!(
            "Installed {} part(s): {} file(s) written, {} removed, {} unchanged (verified with local keys).",
            lock.parts.len(),
            plan.writes.len(),
            plan.removes.len(),
            plan.unchanged
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_ref_is_an_id_and_maybe_a_version() {
        assert_eq!(model_ref("7").ok(), Some((7, None)));
        assert_eq!(model_ref("7@3").ok(), Some((7, Some(3))));
        for bad in ["0", "x", "7@", "7@0", "-1", "7@3@4", "+7"] {
            assert!(model_ref(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_source_is_a_base_with_choices_or_exact_versions() {
        let slots = vec!["reviewer=go-reviewer@^1".to_owned(), "extra=".to_owned()];
        let from = ExportFrom {
            model: None,
            base: Some("standard@1.0.0"),
            slots: &slots,
            additions: &[],
            select: &[],
        };
        let v = source(&from).expect("base");
        assert_eq!(v["overrides"]["reviewer"], "go-reviewer@^1");
        assert!(v["overrides"]["extra"].is_null());
        let select = vec!["claude-code-v2@1.0.0".to_owned()];
        let v = source(&ExportFrom {
            base: None,
            slots: &[],
            select: &select,
            ..from
        })
        .expect("select");
        assert_eq!(v["selection"][0]["slug"], "claude-code-v2");
        let bad = vec!["reviewer".to_owned()];
        assert!(source(&ExportFrom {
            slots: &bad,
            ..from
        })
        .is_err());
        assert!(source(&ExportFrom {
            base: None,
            slots: &[],
            select: &[],
            ..from
        })
        .is_err());
    }
}
