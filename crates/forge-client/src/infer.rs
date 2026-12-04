//! The GitStation project of the current git repository (plan 24 P5): a
//! command or an MCP tool that needs a project and was given none reads
//! `git remote get-url origin`, checks that it is a clone URL of the
//! configured server, and asks the server which project that path is
//! (`GET /api/v1/namespaces/resolve`). An explicit `--project` always wins;
//! when the project cannot be decided this way, the answer is an error
//! (FG-CLI-0012…0014), never a guess.

use crate::config::Config;
use crate::error::{sanitize, ClientError, Exit, Result};
use crate::http::{ApiClient, Method};
use forge_errors::ErrorCode;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use url::Url;

const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// A remote URL longer than this is not a clone URL.
const MAX_REMOTE_BYTES: u64 = 4096;
pub const RESOLVE_PATH: &str = "/api/v1/namespaces/resolve";

/// A project found from the remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inferred {
    pub id: i64,
    /// The project's path on the server (after a move, the new one).
    pub path: String,
}

/// The folder whose origin is read: `GSTN_REPO_DIR`, else the current one.
pub fn repo_dir(env: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf> {
    if let Some(d) = env("GSTN_REPO_DIR").filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(d));
    }
    std::env::current_dir().map_err(|e| {
        ClientError::local(
            ErrorCode::CliProjectNotInferred,
            format!("reason=cwd_unreadable kind={:?}", e.kind()),
        )
    })
}

fn not_inferred(reason: &str, dir: &Path) -> ClientError {
    ClientError::local(
        ErrorCode::CliProjectNotInferred,
        format!("reason={reason} dir={}", dir.display()),
    )
}

/// Variables that would point git at another repository or config than
/// the folder's own (review P5): never inherited by the lookup.
const GIT_ENV_SCRUBBED: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

/// The user's home folder, above which (and at which) no repository is
/// looked for.
pub fn home_dir(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    env(var).filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// `git remote get-url origin` in `dir` (argument vector, 10 s), with the
/// git environment of the caller removed, no fsmonitor, and `home` as the
/// ceiling: a stray `.git` in the home folder or above is never used.
pub fn origin_url(dir: &Path, home: Option<&Path>) -> Result<String> {
    let mut cmd = Command::new("git");
    for var in GIT_ENV_SCRUBBED {
        cmd.env_remove(var);
    }
    // `GIT_CONFIG_KEY_<n>` / `GIT_CONFIG_VALUE_<n>` pairs, whatever n.
    for (k, _) in std::env::vars_os() {
        if k.to_str()
            .is_some_and(|k| k.starts_with("GIT_CONFIG_KEY_") || k.starts_with("GIT_CONFIG_VALUE_"))
        {
            cmd.env_remove(k);
        }
    }
    if let Some(h) = home {
        cmd.env("GIT_CEILING_DIRECTORIES", h);
    }
    let mut child = cmd
        .args(["-c", "core.fsmonitor=false", "remote", "get-url", "origin"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound && !dir.is_dir() {
                not_inferred("not_a_git_repository", dir)
            } else {
                not_inferred("git_not_runnable", dir)
            }
        })?;
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if start.elapsed() > GIT_TIMEOUT => {
                // Best effort: the child is abandoned either way.
                drop(child.kill().and_then(|()| child.wait()));
                return Err(not_inferred("git_timeout", dir));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => return Err(not_inferred("git_failed", dir)),
        }
    };
    match status.code() {
        Some(0) => {}
        Some(2) => return Err(not_inferred("no_origin", dir)),
        Some(128) => return Err(not_inferred("not_a_git_repository", dir)),
        _ => return Err(not_inferred("git_failed", dir)),
    }
    let mut out = Vec::new();
    if let Some(s) = child.stdout.take() {
        s.take(MAX_REMOTE_BYTES)
            .read_to_end(&mut out)
            .map_err(|_| not_inferred("remote_unreadable", dir))?;
    }
    let text = String::from_utf8(out).map_err(|_| not_inferred("remote_unreadable", dir))?;
    let url = text.trim();
    if url.is_empty() {
        return Err(not_inferred("no_origin", dir));
    }
    Ok(url.to_string())
}

fn other(reason: &str, remote_host: Option<&str>) -> ClientError {
    let mut d = format!("reason={reason}");
    if let Some(h) = remote_host {
        d.push_str(&format!(" remote_host={}", sanitize(h)));
    }
    ClientError::local(ErrorCode::CliRemoteOtherServer, d)
}

/// An SSH remote: another host is `other_host`, the server's own
/// `ssh_remote` (no SSH port is known to compare).
fn ssh_refused(host: &str, server_host: &str) -> ClientError {
    if host == server_host {
        other("ssh_remote", Some(host))
    } else {
        other("other_host", Some(host))
    }
}

/// The project path of `remote` when it is a clone URL of `server`.
/// HTTP(S) URLs must match host and port. SSH URLs (`ssh://…`,
/// `user@host:path`) are refused (`ssh_remote`): gstn knows no SSH port of
/// the server, and a host name alone could be another service on it.
pub fn project_path(server: &Url, remote: &str) -> Result<String> {
    let server_host = server.host_str().unwrap_or_default().to_ascii_lowercase();
    let path = if remote.contains("://") {
        let u = Url::parse(remote).map_err(|_| other("unrecognized_url", None))?;
        let host = u.host_str().unwrap_or_default().to_ascii_lowercase();
        match u.scheme() {
            "http" | "https" => {
                if host != server_host
                    || u.port_or_known_default() != server.port_or_known_default()
                {
                    return Err(other("other_host", Some(&host)));
                }
            }
            "ssh" | "git+ssh" => return Err(ssh_refused(&host, &server_host)),
            _ => return Err(other("unrecognized_url", None)),
        }
        // Percent-encoded segments are decoded: the server matches the path.
        percent_encoding::percent_decode_str(u.path())
            .decode_utf8()
            .map_err(|_| other("path_invalid", None))?
            .into_owned()
    } else {
        // scp-like `user@host:path`; a drive letter (`C:\…`) is a local path.
        let Some((left, _path)) = remote.split_once(':') else {
            return Err(other("unrecognized_url", None));
        };
        let host = left
            .rsplit('@')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if host.len() < 2 || left.contains('/') || left.contains('\\') {
            return Err(other("unrecognized_url", None));
        }
        return Err(ssh_refused(&host, &server_host));
    };
    let trimmed = path.trim_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    if trimmed.is_empty()
        || trimmed
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return Err(other("path_invalid", None));
    }
    Ok(trimmed.to_string())
}

/// Ask the server which project `path` is.
pub fn resolve(api: &ApiClient, path: &str) -> Result<Inferred> {
    let q = [("path".to_string(), path.to_string())];
    let body = match api.request(Method::Get, RESOLVE_PATH, &q, None) {
        Ok(r) => r.body,
        Err(e) if e.exit() == Exit::NotFound => {
            return Err(ClientError::local(
                ErrorCode::CliRemoteNotAProject,
                format!("reason=not_found path={}", sanitize(path)),
            )
            .with_request_id(e.request_id().map(str::to_string)))
        }
        Err(e) => return Err(e),
    };
    let kind = body.get("kind").and_then(Value::as_str).unwrap_or_default();
    if kind != "project" {
        return Err(ClientError::local(
            ErrorCode::CliRemoteNotAProject,
            format!(
                "reason=not_a_project kind={} path={}",
                sanitize(kind),
                sanitize(path)
            ),
        ));
    }
    let id = body
        .get("project_id")
        .and_then(Value::as_i64)
        .filter(|id| *id >= 1)
        .ok_or_else(|| {
            ClientError::local(
                ErrorCode::CliResponseInvalid,
                "reason=resolution_without_project_id",
            )
        })?;
    let canonical = body
        .get("canonical_path")
        .and_then(Value::as_str)
        .map_or_else(|| path.to_string(), sanitize);
    Ok(Inferred {
        id,
        path: canonical,
    })
}

/// The whole inference: folder → origin → path → project.
pub fn infer(
    cfg: &Config,
    api: &ApiClient,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Inferred> {
    let dir = repo_dir(env)?;
    let url = origin_url(&dir, home_dir(env).as_deref())?;
    let path = project_path(&cfg.host, &url)?;
    resolve(api, &path)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;

    fn server(u: &str) -> Url {
        Url::parse(u).expect("url")
    }

    #[test]
    fn clone_urls_of_the_server_give_the_path() {
        let s = server("https://git.example.internal/");
        for (remote, want) in [
            ("https://git.example.internal/team/app.git", "team/app"),
            (
                "https://alice@git.example.internal:443/team/sub/app.git/",
                "team/sub/app",
            ),
            ("https://GIT.example.internal/team/app", "team/app"),
        ] {
            assert_eq!(project_path(&s, remote).expect(remote), want, "{remote}");
        }
    }

    #[test]
    fn other_remotes_are_refused_never_guessed() {
        let s = server("http://127.0.0.1:3306/");
        for (remote, reason) in [
            ("https://github.com/team/app.git", "other_host"),
            ("http://127.0.0.1:3000/team/app.git", "other_host"),
            ("git@github.com:team/app.git", "other_host"),
            ("C:\\repos\\app", "unrecognized_url"),
            ("/srv/git/app.git", "unrecognized_url"),
            ("file:///srv/git/app.git", "unrecognized_url"),
            ("http://127.0.0.1:3306/", "path_invalid"),
            ("git@127.0.0.1:team/app.git", "ssh_remote"),
            ("ssh://git@127.0.0.1:3306/team/app.git", "ssh_remote"),
            ("ssh://git@127.0.0.1/team/app.git", "ssh_remote"),
            ("http://127.0.0.1:3306/team//app.git", "path_invalid"),
        ] {
            let e = project_path(&s, remote).expect_err(remote);
            assert_eq!(e.code_id(), "FG-CLI-0013", "{remote}");
            assert!(
                e.detail().unwrap_or_default().contains(reason),
                "{remote}: {:?}",
                e.detail()
            );
            assert!(
                !e.detail().unwrap_or_default().contains("team"),
                "the remote's path is not echoed"
            );
        }
    }
}
