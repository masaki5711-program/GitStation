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
//!   Then the plan is applied as one unit ([`apply`]): every new file is
//!   first staged as a temporary file beside its target; only when all are
//!   staged are they renamed into place (each existing target moved aside
//!   first, the dropped part files moved aside, the lock last), every
//!   directory on the way checked again just before its rename. Any
//!   failure removes the staged files and puts every moved file back, so a
//!   failed install leaves the tree as it was (directories it created may
//!   stay, empty).

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use forge_agent::{
    check_install_path, plan_install, read_export_zip, verify_lock, Lock, Problem, LOCK_PATH,
    MAX_EXPORT_BYTES,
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

/// The file `rel` is ours to replace or remove: every directory on the way
/// a real directory (no symlink or junction), the file itself absent or a
/// regular file. Checked when staging and again just before each rename.
fn check_chain(root: &Path, rel: &str) -> std::result::Result<(), String> {
    let parts: Vec<&str> = rel.split('/').collect();
    let mut at = root.to_path_buf();
    for (i, part) in parts.iter().enumerate() {
        at.push(part);
        let last = i + 1 == parts.len();
        match std::fs::symlink_metadata(&at) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("install_target kind={:?} path={rel}", e.kind())),
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!("install_target_irregular path={rel}"))
            }
            Ok(m) if (last && !m.is_file()) || (!last && !m.is_dir()) => {
                return Err(format!("install_target_irregular path={rel}"))
            }
            Ok(_) => {}
        }
    }
    Ok(())
}

/// Create the directories of `rel` one by one, refusing a symlink on the
/// way (`create_dir_all` would follow one).
fn make_dirs(root: &Path, rel: &str) -> std::result::Result<(), String> {
    let mut at = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
            Ok(_) => return Err(format!("install_target_irregular path={rel}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&at)
                    .map_err(|e| format!("install_mkdir kind={:?} path={rel}", e.kind()))?;
            }
            Err(e) => return Err(format!("install_target kind={:?} path={rel}", e.kind())),
        }
    }
    Ok(())
}

/// A sibling of `rel`'s target: `.<name>.gstn-<what>-<pid>`.
fn sibling(root: &Path, rel: &str, what: &str) -> std::result::Result<PathBuf, String> {
    let full = root.join(rel);
    let name = full
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| format!("install_path_invalid path={rel}"))?;
    let dir = full
        .parent()
        .ok_or_else(|| format!("install_path_invalid path={rel}"))?;
    Ok(dir.join(format!(".{name}.gstn-{what}-{}", std::process::id())))
}

/// One step of an applied plan, kept to undo it.
enum Done {
    /// `rel` did not exist; the new file is there now.
    Created(String),
    /// `rel` was moved to the backup (and maybe replaced by a new file).
    MovedAside {
        rel: String,
        backup: PathBuf,
        replaced: bool,
    },
}

/// Apply `writes` (the lock among them is renamed last) and `removes` as one
/// unit (module docs). `Ok` holds backups that could not be deleted after
/// success (named, never silently kept). On failure the tree is restored;
/// a restore that itself fails is named in the error.
pub(crate) fn apply(
    root: &Path,
    writes: &[(String, Vec<u8>)],
    removes: &[String],
) -> std::result::Result<Vec<String>, String> {
    // 1. Stage every new file.
    let mut staged: Vec<(String, PathBuf)> = Vec::new();
    let mut stage = || -> std::result::Result<(), String> {
        for (rel, bytes) in writes {
            check_chain(root, rel)?;
            make_dirs(root, rel)?;
            let tmp = sibling(root, rel, "install")?;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e| format!("install_write kind={:?} path={rel}", e.kind()))?;
            staged.push((rel.clone(), tmp)); // clone: the undo list owns it
            f.write_all(bytes)
                .and_then(|()| f.sync_all())
                .map_err(|e| format!("install_write kind={:?} path={rel}", e.kind()))?;
        }
        Ok(())
    };
    if let Err(e) = stage() {
        return Err(with_leftovers(e, discard(&staged)));
    }
    // 2. Rename into place: the lock last, removals before it.
    let mut order: Vec<usize> = (0..staged.len()).collect();
    order.sort_by_key(|i| staged[*i].0 == LOCK_PATH);
    let mut done: Vec<Done> = Vec::new();
    let mut commit = |i: Option<usize>, rel: &str| -> std::result::Result<(), String> {
        check_chain(root, rel)?;
        let full = root.join(rel);
        let exists = full.symlink_metadata().is_ok();
        if exists {
            let backup = sibling(root, rel, "backup")?;
            // A rename replaces an existing file on Unix: never one of the
            // person's own that happens to carry the backup's name.
            if backup.symlink_metadata().is_ok() {
                return Err(format!("install_backup_exists path={rel}"));
            }
            std::fs::rename(&full, &backup)
                .map_err(|e| format!("install_move kind={:?} path={rel}", e.kind()))?;
            done.push(Done::MovedAside {
                rel: rel.to_owned(),
                backup,
                replaced: false,
            });
        }
        let Some(i) = i else { return Ok(()) };
        std::fs::rename(&staged[i].1, &full)
            .map_err(|e| format!("install_rename kind={:?} path={rel}", e.kind()))?;
        match done.last_mut() {
            Some(Done::MovedAside {
                rel: r, replaced, ..
            }) if exists && r.as_str() == rel => *replaced = true,
            _ => done.push(Done::Created(rel.to_owned())),
        }
        Ok(())
    };
    let lock_at = order.iter().position(|i| staged[*i].0 == LOCK_PATH);
    let (before_lock, lock) = order.split_at(lock_at.unwrap_or(order.len()));
    let mut result = before_lock
        .iter()
        .try_for_each(|i| commit(Some(*i), &staged[*i].0.clone()));
    if result.is_ok() {
        result = removes.iter().try_for_each(|rel| commit(None, rel));
    }
    if result.is_ok() {
        result = lock
            .iter()
            .try_for_each(|i| commit(Some(*i), &staged[*i].0.clone()));
    }
    if let Err(e) = result {
        let mut left = undo(root, &done);
        left.extend(discard(&staged));
        return Err(with_leftovers(e, left));
    }
    // 3. Success: the backups go.
    Ok(done
        .iter()
        .filter_map(|d| match d {
            Done::MovedAside { backup, .. } => std::fs::remove_file(backup)
                .err()
                .map(|_| backup.display().to_string()),
            Done::Created(_) => None,
        })
        .collect())
}

/// Undo applied steps, newest first; the paths that could not be restored.
/// A step whose path is no longer ours (`check_chain`: a symlink, junction
/// or other non-file appeared on the way) is not touched: its new file and
/// its backup stay where they are, named.
fn undo(root: &Path, done: &[Done]) -> Vec<String> {
    let mut left = Vec::new();
    for d in done.iter().rev() {
        let rel = match d {
            Done::Created(rel) | Done::MovedAside { rel, .. } => rel,
        };
        if check_chain(root, rel).is_err() {
            left.push(rel.clone()); // clone: named in the error
            if let Done::MovedAside { backup, .. } = d {
                left.push(backup.display().to_string());
            }
            continue;
        }
        match d {
            Done::Created(rel) => {
                if std::fs::remove_file(root.join(rel)).is_err() {
                    left.push(rel.clone()); // clone: named in the error
                }
            }
            Done::MovedAside {
                rel,
                backup,
                replaced,
            } => {
                let full = root.join(rel);
                if *replaced && std::fs::remove_file(&full).is_err() {
                    left.push(rel.clone()); // clone: as above
                    continue;
                }
                if std::fs::rename(backup, &full).is_err() {
                    left.push(backup.display().to_string());
                }
            }
        }
    }
    left
}

/// Remove staged temporary files that were not renamed; those left behind.
fn discard(staged: &[(String, PathBuf)]) -> Vec<String> {
    staged
        .iter()
        .filter(|(_, tmp)| tmp.symlink_metadata().is_ok())
        .filter(|(_, tmp)| std::fs::remove_file(tmp).is_err())
        .map(|(_, tmp)| tmp.display().to_string())
        .collect()
}

fn with_leftovers(e: String, left: Vec<String>) -> String {
    if left.is_empty() {
        e
    } else {
        format!("{e} restore_incomplete={}", left.join(","))
    }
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
        // A current-lock entry outside the install area is never read,
        // written or removed: `plan_install` refuses it (`lock_unreadable`).
        if check_install_path(&rel).is_err() {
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
    // Every path the plan touches is an install path (the ZIP reader and
    // `plan_install` checked them; checked again before the file system).
    if plan
        .writes
        .iter()
        .map(|(p, _)| p)
        .chain(&plan.removes)
        .any(|p| p != LOCK_PATH && check_install_path(p).is_err())
    {
        return Err(input("install_path_invalid"));
    }
    let backups_left = apply(&root, &plan.writes, &plan.removes).map_err(|e| input(&e))?;
    let value = json!({
        "installed": true,
        "root": root.display().to_string(),
        "parts": lock.parts.len(),
        "written": plan.writes.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
        "removed": plan.removes,
        "unchanged": plan.unchanged,
        "keys": "local",
        "backups_left": backups_left,
        "problems": [],
    });
    report(
        cli,
        io,
        value,
        &[],
        &format!(
            "Installed {} part(s): {} file(s) written, {} removed, {} unchanged (verified with local keys).{}",
            lock.parts.len(),
            plan.writes.len(),
            plan.removes.len(),
            plan.unchanged,
            if backups_left.is_empty() {
                String::new()
            } else {
                format!(" Could not delete the backup(s): {}.", backups_left.join(", "))
            }
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every file under `root` with its bytes (review of P2: a failed
    /// apply leaves exactly the tree it found).
    fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).expect("dir") {
                let p = e.expect("entry").path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let rel = p.strip_prefix(root).expect("under root");
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    out.insert(rel, std::fs::read(&p).expect("read"));
                }
            }
        }
        out
    }

    fn w(rel: &str, bytes: &str) -> (String, Vec<u8>) {
        (rel.to_owned(), bytes.as_bytes().to_vec())
    }

    #[test]
    fn a_staging_failure_writes_nothing() {
        let root = tempfile::tempdir().expect("root");
        std::fs::write(root.path().join("a.md"), "old").expect("a");
        std::fs::write(root.path().join("b"), "a file, not a directory").expect("b");
        let before = tree(root.path());
        let err = apply(root.path(), &[w("a.md", "new"), w("b/f.md", "x")], &[]).unwrap_err();
        assert!(err.contains("install_target_irregular"), "{err}");
        assert_eq!(tree(root.path()), before);
    }

    #[test]
    fn a_failure_while_renaming_restores_every_file() {
        let root = tempfile::tempdir().expect("root");
        std::fs::write(root.path().join("a.md"), "old").expect("a");
        std::fs::create_dir_all(root.path().join("gone/x")).expect("dir");
        let before = tree(root.path());
        // `a.md` and `c.md` are renamed into place before the removal of a
        // directory fails: both are undone.
        let err = apply(
            root.path(),
            &[w("a.md", "new"), w("c.md", "c"), w(LOCK_PATH, "lock")],
            &["gone/x".to_owned()],
        )
        .unwrap_err();
        assert!(err.contains("install_target_irregular"), "{err}");
        assert!(!err.contains("restore_incomplete"), "{err}");
        assert_eq!(tree(root.path()), before);
        assert!(!root.path().join(LOCK_PATH).exists());
    }

    #[test]
    fn an_existing_file_at_the_backup_name_is_never_replaced() {
        let root = tempfile::tempdir().expect("root");
        std::fs::write(root.path().join("a.md"), "old").expect("a");
        let backup = format!(".a.md.gstn-backup-{}", std::process::id());
        std::fs::write(root.path().join(&backup), "the person's own").expect("own");
        let before = tree(root.path());
        let err = apply(root.path(), &[w("a.md", "new")], &[]).unwrap_err();
        assert!(err.contains("install_backup_exists"), "{err}");
        assert_eq!(tree(root.path()), before);
    }

    #[test]
    fn undo_never_touches_a_path_that_changed_shape_and_names_it() {
        let root = tempfile::tempdir().expect("root");
        // `d/new.md` was created, then `d` became a file; `a.md` was moved
        // aside, then a directory appeared at `a.md`.
        std::fs::write(root.path().join("d"), "now a file").expect("d");
        std::fs::create_dir(root.path().join("a.md")).expect("a dir");
        let backup = root.path().join(".a.md.gstn-backup-test");
        std::fs::write(&backup, "old").expect("backup");
        let left = undo(
            root.path(),
            &[
                Done::Created("d/new.md".to_owned()),
                Done::MovedAside {
                    rel: "a.md".to_owned(),
                    backup: backup.clone(),
                    replaced: true,
                },
            ],
        );
        assert!(left.iter().any(|l| l.contains("d/new.md")), "{left:?}");
        assert!(
            left.iter().any(|l| l.contains(".a.md.gstn-backup-test")),
            "{left:?}"
        );
        assert_eq!(std::fs::read(&backup).expect("kept"), b"old");
        assert!(root.path().join("a.md").is_dir());
        assert_eq!(
            std::fs::read(root.path().join("d")).expect("d"),
            b"now a file"
        );
    }

    #[test]
    fn a_successful_apply_replaces_removes_and_leaves_no_backup() {
        let root = tempfile::tempdir().expect("root");
        std::fs::write(root.path().join("a.md"), "old").expect("a");
        std::fs::write(root.path().join("drop.md"), "dropped").expect("drop");
        let left = apply(
            root.path(),
            &[w(LOCK_PATH, "lock"), w("a.md", "new"), w("n/new.md", "n")],
            &["drop.md".to_owned()],
        )
        .expect("applied");
        assert!(left.is_empty(), "{left:?}");
        let after = tree(root.path());
        let paths: Vec<&str> = after.keys().map(String::as_str).collect();
        assert_eq!(paths, [LOCK_PATH, "a.md", "n/new.md"]);
        assert_eq!(after["a.md"], b"new");
    }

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
