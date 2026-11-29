//! Child-process helpers for the git wrapper: pipe I/O and reaping.

use std::io;
use std::time::Duration;

use forge_errors::ForgeError;
use tokio::io::{AsyncRead, AsyncReadExt};

/// git may exit before reading all of stdin; its exit status (and stderr)
/// then explains the failure better than the pipe error.
pub(crate) fn ignore_broken_pipe(r: io::Result<()>) -> io::Result<()> {
    match r {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

/// Read up to `cap` bytes; returns `(bytes, overflowed)`.
pub(crate) async fn read_capped<R: AsyncRead + Unpin>(
    reader: Option<R>,
    cap: usize,
) -> io::Result<(Vec<u8>, bool)> {
    let Some(reader) = reader else {
        return Ok((Vec::new(), false));
    };
    let mut buf = Vec::new();
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    reader.take(limit).read_to_end(&mut buf).await?;
    let overflow = buf.len() > cap;
    buf.truncate(cap);
    Ok((buf, overflow))
}

/// Start `cmd` on tokio's blocking pool, not in the caller's poll
/// (ADR-0037 Amendment 2026-11-29 g, merge load test §18): starting a
/// process blocks its thread — on Windows `CreateProcess` took tens of ms
/// per git call under load — so two futures of one task (the prepare job's
/// overlapping steps) and the other tasks of that runtime thread waited for
/// each other's spawns. A child whose caller was dropped meanwhile is killed
/// when tokio drops it (`kill_on_drop`, set by the command builder). A
/// blocking task that panicked or was cancelled (runtime shutdown) is an
/// error, never a missing child.
pub(crate) async fn spawn_off_thread(
    mut cmd: tokio::process::Command,
) -> io::Result<tokio::process::Child> {
    match tokio::task::spawn_blocking(move || cmd.spawn()).await {
        Ok(spawned) => spawned,
        Err(join) => Err(io::Error::other(join)),
    }
}

/// How long [`reap`] waits for a killed child.
const REAP_TIMEOUT: Duration = Duration::from_secs(5);

/// Why [`reap`] could not confirm the child is gone. The child may still be
/// running (and holding repository locks): callers attach it to the error they
/// return ([`ReapFailure::attach`]), so the boundary logs it once, with
/// `request_id` and the error code.
#[derive(Debug)]
pub(crate) struct ReapFailure {
    kind: &'static str,
    detail: String,
}

impl ReapFailure {
    /// `reap_failed=<kill_failed|wait_failed|wait_timeout>` (+ `reap_error`).
    pub(crate) fn attach(&self, err: ForgeError) -> ForgeError {
        err.with_context("reap_failed", self.kind)
            .with_context("reap_error", &self.detail)
    }
}

/// Attach a reap failure, if any, to `err`.
pub(crate) fn with_reap(err: ForgeError, reap: Result<(), ReapFailure>) -> ForgeError {
    match reap {
        Ok(()) => err,
        Err(f) => f.attach(err),
    }
}

/// Kill and reap a child we are abandoning (bounded wait).
pub(crate) async fn reap(child: &mut tokio::process::Child) -> Result<(), ReapFailure> {
    let kill = child.start_kill();
    match tokio::time::timeout(REAP_TIMEOUT, child.wait()).await {
        Ok(Ok(_)) => Ok(()),
        // An exited child refuses the kill; the wait above is what counts.
        Ok(Err(e)) => Err(ReapFailure {
            kind: "wait_failed",
            detail: e.to_string(),
        }),
        Err(_) => Err(ReapFailure {
            kind: match kill {
                Err(_) => "kill_failed",
                Ok(()) => "wait_timeout",
            },
            detail: match kill {
                Err(e) => e.to_string(),
                Ok(()) => format!("not reaped within {} ms", REAP_TIMEOUT.as_millis()),
            },
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process started off the task's thread is a live tokio child:
    /// its pipes and exit status work as after an in-poll spawn.
    #[tokio::test]
    async fn spawn_off_thread_starts_a_live_child() {
        let mut cmd = tokio::process::Command::new("git");
        cmd.arg("--version")
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true);
        let child = spawn_off_thread(cmd).await.expect("git starts");
        let out = child.wait_with_output().await.expect("git ends");
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("git version"));
    }

    /// A binary that cannot start is the spawn's own error, as before.
    #[tokio::test]
    async fn spawn_off_thread_returns_the_spawn_error() {
        let cmd = tokio::process::Command::new("forge-no-such-binary-for-this-test");
        let err = spawn_off_thread(cmd).await.expect_err("no such binary");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    /// Two spawns joined on one task of a single-threaded runtime both
    /// start and end (the prepare job's overlapping steps, ADR-0037
    /// Amendment 2026-11-29 g): the blocking pool serves them while the
    /// runtime's only thread polls the task.
    #[tokio::test(flavor = "current_thread")]
    async fn two_spawns_joined_on_one_task_both_start() {
        let start = || {
            let mut cmd = tokio::process::Command::new("git");
            cmd.arg("--version")
                .stdout(std::process::Stdio::null())
                .kill_on_drop(true);
            spawn_off_thread(cmd)
        };
        let (a, b) = tokio::join!(start(), start());
        for child in [a, b] {
            let status = child.expect("git starts").wait().await.expect("git ends");
            assert!(status.success());
        }
    }
}
