//! The single git subprocess wrapper.
//!
//! Argument layout (CLAUDE.md §3-5):
//!
//! ```text
//! git [-c key=value]* <subcommand> <options>* [--end-of-options <revisions>*] [-- <paths>*]
//! ```
//!
//! - options are `&'static str` (or crate-internal forge-generated values), so
//!   user input can never reach the option position;
//! - revisions (refs, object ids) follow `--end-of-options`, paths follow `--`
//!   (a validated full object id may instead be a plain operand where a
//!   subcommand refuses the marker: `object_id_operand`, `git grep`)
//!   — the two are different for git (`git log -- main` means the *path* main);
//! - the environment is cleared and rebuilt (no inherited `GIT_*`), the target
//!   repository is pinned with `GIT_DIR`, the global config is forge-owned;
//! - stdin, stdout and stderr are pumped concurrently (no pipe deadlock),
//!   stdout is capped, there is a total timeout, a global concurrency limit,
//!   and the exit status is checked.
//!
//! Captured runs ([`GitCommand::output`]) kill only the direct child on
//! timeout (they are short and spawn no long-lived helpers), unless the
//! command asked for its process tree (`supervise_tree`, crate-internal: the
//! maintenance steps, M3 O3, whose `gc` starts `repack` / `pack-objects`).
//! Streaming runs ([`GitCommand::spawn_stream`], `stream.rs`) always kill
//! the whole process group (Unix) / Job Object (Windows), helpers such as
//! `pack-objects` included.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use crate::config::GitConfig;

use forge_errors::{ErrorCode, ForgeError};

use crate::process::{ignore_broken_pipe, read_capped, reap, with_reap};
use crate::process_tree::ProcessTree;
use crate::redact::stderr_head;
pub use crate::revision::Revision;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;

/// `CREATE_NO_WINDOW` (winbase.h): start a console program without a console window.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Captured stderr is for logs only; keep a bounded tail.
pub(crate) const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Handle shared by everything that runs git. Cheap to clone.
#[derive(Debug, Clone)]
pub struct Git {
    config: Arc<GitConfig>,
    slots: Arc<Semaphore>,
    pub(crate) streams: crate::stream::StreamLimits,
    /// The merge bases this handle and its clones asked git for
    /// (`crate::merge_base_memo`).
    pub(crate) merge_bases_known: Arc<crate::merge_base_memo::MergeBaseMemo>,
    /// The raw tree diffs this handle and its clones asked git for
    /// (`crate::diff_memo`, ADR-0037 Amendment 2026-11-30 j).
    pub(crate) diffs_known: Arc<crate::diff_memo::DiffMemo>,
    /// git answered `merge-tree --stdin` with its usage error (before
    /// 2.40): `crate::batched` asks one merge at a time from then on.
    pub(crate) merge_tree_stdin_missing: Arc<std::sync::atomic::AtomicBool>,
}

/// Captured result of a successful invocation. stderr is not exposed: it may
/// contain paths and must never reach a user (CLAUDE.md §3-3).
#[derive(Debug)]
pub struct GitOutput {
    pub stdout: Vec<u8>,
}

/// A captured run whose exit code may be one of several results
/// ([`GitCommand::output_accepting`]).
#[derive(Debug)]
pub(crate) struct Captured {
    pub(crate) output: GitOutput,
    /// The cap stopped git: stdout is a prefix, the exit code unknown.
    pub(crate) truncated: bool,
    /// One of the accepted codes; `None` exactly when `truncated`.
    pub(crate) exit_code: Option<i32>,
    /// The redacted head of stderr, for the log context only (an accepted
    /// non-zero exit explains itself there: `fsck`, M3 O3).
    pub(crate) stderr: String,
}

impl GitOutput {
    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

impl Git {
    pub fn new(config: GitConfig) -> Self {
        let slots = Arc::new(Semaphore::new(config.max_concurrency.max(1)));
        let streams = crate::stream::StreamLimits::new(&config);
        Self {
            config: Arc::new(config),
            slots,
            streams,
            merge_bases_known: Arc::default(),
            diffs_known: Arc::default(),
            merge_tree_stdin_missing: Arc::default(),
        }
    }

    pub fn config(&self) -> &GitConfig {
        &self.config
    }

    /// Start building `git <subcommand> …`.
    ///
    /// A pack-heavy subcommand ([`crate::config::PACK_HEAVY_SUBCOMMANDS`])
    /// starts with the memory caps of [`GitConfig::pack`] as its first `-c`.
    pub fn command(&self, subcommand: &'static str) -> GitCommand {
        let config = if crate::config::PACK_HEAVY_SUBCOMMANDS.contains(&subcommand) {
            crate::config::pack_cap_overrides(&self.config.pack)
                .into_iter()
                .map(|(k, v)| (k, OsString::from(v)))
                .collect()
        } else {
            Vec::new()
        };
        GitCommand {
            git: self.clone(),
            subcommand,
            config,
            options: Vec::new(),
            object_operands: Vec::new(),
            revisions: Vec::new(),
            paths: Vec::new(),
            git_dir: None,
            cwd: None,
            envs: Vec::new(),
            stdin: None,
            #[cfg(test)]
            hold_stdin: false,
            option_like_value: false,
            supervise_tree: false,
            timeout: None,
            idle_timeout: None,
        }
    }
}

/// The `Git-Protocol` value git may see, or `None` (dropped): non-empty, at
/// most 256 bytes, only `[A-Za-z0-9=:._-]`.
pub(crate) fn sanitize_git_protocol(value: &str) -> Option<&str> {
    let valid = !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"=:._-".contains(&b));
    valid.then_some(value)
}

/// One git invocation being built.
#[derive(Debug)]
pub struct GitCommand {
    pub(crate) git: Git,
    pub(crate) subcommand: &'static str,
    config: Vec<(&'static str, OsString)>,
    options: Vec<OsString>,
    /// Full hex object ids placed right after the options, without
    /// `--end-of-options` (see [`GitCommand::object_id_operand`]).
    object_operands: Vec<OsString>,
    revisions: Vec<OsString>,
    paths: Vec<OsString>,
    git_dir: Option<PathBuf>,
    cwd: Option<PathBuf>,
    envs: Vec<(&'static str, OsString)>,
    pub(crate) stdin: Option<Vec<u8>>,
    /// Keep stdin open without writing (tests: simulate a stalled client).
    #[cfg(test)]
    hold_stdin: bool,
    /// Set when a forge-generated value starts with `-` (refused at run time).
    pub(crate) option_like_value: bool,
    /// Captured runs: kill the whole process tree (group / Job Object) on a
    /// timeout, an overflow or a drop, not only the direct child (M3 O3).
    supervise_tree: bool,
    /// `None`: `GitConfig::timeout_total` (captured) /
    /// `GitConfig::stream_timeout_total` (streaming).
    pub(crate) timeout: Option<Duration>,
    /// Streaming only; `None`: `GitConfig::stream_idle_timeout`.
    pub(crate) idle_timeout: Option<Duration>,
}

/// Variables passed through from the server process. Everything else
/// (notably every `GIT_*`) is dropped.
const PASSTHROUGH_ENV: &[&str] = &["PATH", "SystemRoot", "SYSTEMROOT", "TEMP", "TMP", "TMPDIR"];

impl GitCommand {
    /// A fixed option or argument. `&'static str` keeps user input out of the
    /// option position by construction.
    #[must_use]
    pub fn arg(mut self, arg: &'static str) -> Self {
        self.options.push(OsString::from(arg));
        self
    }

    /// A forge-generated value in the option position (config values, paths
    /// forge derived itself). Crate-internal on purpose.
    #[must_use]
    pub(crate) fn arg_owned(mut self, arg: impl AsRef<OsStr>) -> Self {
        let arg = arg.as_ref();
        // A forge-generated value must never look like an option; `output()`
        // refuses to run such a command instead of passing it to git.
        if arg.to_string_lossy().starts_with('-') {
            self.option_like_value = true;
        }
        self.options.push(arg.to_os_string());
        self
    }

    /// `--exclude=<ref>` (rev-list: leave this ref out of the next
    /// `--all` / `--glob`). A validated `RefName` starts with `refs/` and holds no
    /// glob character, so the pattern names exactly that ref.
    #[must_use]
    pub(crate) fn exclude_ref(mut self, name: &forge_core::RefName) -> Self {
        self.options
            .push(OsString::from(format!("--exclude={}", name.as_str())));
        self
    }

    /// `--exclude=<glob>` (rev-list: leave every ref matching the glob out
    /// of the NEXT `--all` / `--branches` / `--glob`, so it must come right
    /// before it). Only forge's own `&'static str` patterns reach it
    /// (`hidden_refs::HIDDEN_REF_GLOB`).
    #[must_use]
    pub(crate) fn exclude_glob(mut self, glob: &'static str) -> Self {
        self.options
            .push(OsString::from(format!("--exclude={glob}")));
        self
    }

    /// `--prune=<seconds>.seconds.ago` (gc, M3 O3): a fixed option whose
    /// only variable part is a number forge computed.
    #[must_use]
    pub(crate) fn prune_seconds_ago(mut self, seconds: u64) -> Self {
        self.options
            .push(OsString::from(format!("--prune={seconds}.seconds.ago")));
        self
    }

    /// `--glob=<pattern>` (rev-list: every ref matching the pattern). Only
    /// forge-built `refs/…/*` patterns (never user input) reach it.
    #[must_use]
    pub(crate) fn ref_glob(mut self, pattern: &str) -> Self {
        self.options
            .push(OsString::from(format!("--glob={pattern}")));
        self
    }

    /// A revision (ref or object id), placed after `--end-of-options`.
    #[must_use]
    pub fn revision(mut self, rev: impl Into<Revision>) -> Self {
        self.revisions.push(OsString::from(rev.into().0));
        self
    }

    /// A full hex object id as an operand right after the options, with no
    /// `--end-of-options` before it. Only for subcommands that refuse that
    /// marker on the minimum git (2.38–2.43 `git grep` answers "option
    /// '--end-of-options' must come before non-option arguments"). Safe
    /// without the marker: [`Revision::object_id`] admits only 40 / 64 hex
    /// digits, which never start with `-`; anything else is refused here.
    pub(crate) fn object_id_operand(mut self, rev: &Revision) -> Result<Self, ForgeError> {
        let id = Revision::object_id(&rev.0)?;
        self.object_operands.push(OsString::from(id.0));
        Ok(self)
    }

    /// An operand placed after `--end-of-options` that is not a revision:
    /// the destination and the refspecs of the push mirror (M3 O2: a URL
    /// that passed forge-core's mirror policy — it starts with `http` — and
    /// forge's own constant refspecs). Crate-internal: the caller vouches
    /// for the value.
    #[must_use]
    pub(crate) fn end_operand(mut self, value: OsString) -> Self {
        self.revisions.push(value);
        self
    }

    /// A path or pathspec, placed after `--`.
    #[must_use]
    pub fn path(mut self, path: impl AsRef<OsStr>) -> Self {
        self.paths.push(path.as_ref().to_os_string());
        self
    }

    /// `git -c key=value` for this invocation only (e.g. forcing
    /// `core.hooksPath` on every receive-pack). Crate-internal: `-c` counts as
    /// protected config (hooks, pack-objects hook), so values are forge-owned.
    #[must_use]
    pub(crate) fn config_override(mut self, key: &'static str, value: impl AsRef<OsStr>) -> Self {
        self.config.push((key, value.as_ref().to_os_string()));
        self
    }

    /// Replace every earlier `-c key=…` of this invocation with one
    /// `key=value` (M3 X8: receive-pack's `core.hooksPath` becomes the push
    /// hooks directory). Crate-internal, like [`Self::config_override`].
    #[must_use]
    pub(crate) fn replace_config(mut self, key: &'static str, value: impl AsRef<OsStr>) -> Self {
        self.config.retain(|(k, _)| *k != key);
        self.config_override(key, value)
    }

    /// Pin the repository (`GIT_DIR`) and run inside it — git never discovers
    /// a repository by walking up from the working directory.
    #[must_use]
    pub fn repo(mut self, git_dir: impl AsRef<Path>) -> Self {
        let dir = git_dir.as_ref().to_path_buf();
        self.cwd = Some(dir.clone()); // clone: the same path is both GIT_DIR and cwd
        self.git_dir = Some(dir);
        self
    }

    /// Working directory without a repository (discovery never leaves this
    /// directory: its parent is set as `GIT_CEILING_DIRECTORIES`).
    #[must_use]
    pub fn current_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.cwd = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Pass the client's `Git-Protocol` header as `GIT_PROTOCOL` (the only
    /// git variable a caller may set). Anything but `key[=value]` pairs
    /// separated by `:` (e.g. `version=2`) is dropped, so a client cannot
    /// smuggle other settings.
    #[must_use]
    pub fn git_protocol(mut self, value: &str) -> Self {
        if let Some(valid) = sanitize_git_protocol(value) {
            self.envs.push(("GIT_PROTOCOL", OsString::from(valid)));
        }
        self
    }

    /// A forge-set environment variable (M3 R4: the commit identity of a
    /// merge, `commit.rs`). Crate-internal: only forge's own keys and
    /// validated values reach it; the pinned variables (`HOME`,
    /// `GIT_CONFIG_*`, `GIT_DIR`, …) are applied after and win.
    #[must_use]
    pub(crate) fn env(mut self, key: &'static str, value: OsString) -> Self {
        self.envs.push((key, value));
        self
    }

    #[must_use]
    pub fn stdin(mut self, input: Vec<u8>) -> Self {
        self.stdin = Some(input);
        self
    }

    /// A caller-set environment variable (tests: what git would see).
    #[cfg(test)]
    pub(crate) fn env_value(&self, key: &str) -> Option<&OsStr> {
        self.envs
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_os_str())
    }

    #[cfg(test)]
    #[must_use]
    fn hold_stdin_open(mut self) -> Self {
        self.hold_stdin = true;
        self
    }

    /// Captured runs only: put git into its own process group (Unix) / Job
    /// Object (Windows) so a timeout, an overflow or a dropped run kills its
    /// helpers too (`gc` → `repack` → `pack-objects`; M3 O3). Streams always
    /// do this. The tree is released once git exited by itself.
    #[must_use]
    pub(crate) fn supervise_tree(mut self) -> Self {
        self.supervise_tree = true;
        self
    }

    /// Total timeout for this invocation (captured or streaming).
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Idle timeout for a stream: no bytes in either direction for this long
    /// kills it (FG-GIT-0002 `kind=idle`). Ignored by [`GitCommand::output`].
    #[must_use]
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = Some(timeout);
        self
    }

    fn total_timeout(&self) -> Duration {
        self.timeout.unwrap_or(self.git.config().timeout_total)
    }

    /// The full argument vector after `git` (for tests and logs).
    pub fn argv(&self) -> Vec<OsString> {
        let mut v = Vec::new();
        for (key, value) in &self.config {
            let mut kv = OsString::from(*key);
            kv.push("=");
            kv.push(value);
            v.push(OsString::from("-c"));
            v.push(kv);
        }
        v.push(OsString::from(self.subcommand));
        v.extend(self.options.iter().cloned());
        v.extend(self.object_operands.iter().cloned());
        if !self.revisions.is_empty() {
            v.push(OsString::from("--end-of-options"));
            v.extend(self.revisions.iter().cloned());
        }
        if !self.paths.is_empty() {
            v.push(OsString::from("--"));
            v.extend(self.paths.iter().cloned());
        }
        v
    }

    /// Build the `tokio::process::Command` with the scrubbed environment.
    /// `stream`: stdin is always piped (the caller writes it).
    pub(crate) fn build(&self, stream: bool) -> tokio::process::Command {
        let config = self.git.config();
        let mut cmd = tokio::process::Command::new(&config.bin);
        // On Windows a console program started by a process without a
        // console (forge serve / worker run detached) gets a new console
        // window of its own: every git call flashed a terminal on the
        // server's desktop. CREATE_NO_WINDOW starts it without one.
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.env_clear();
        for key in PASSTHROUGH_ENV {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        // Caller-provided variables first (GIT_PROTOCOL, and the commit
        // identity of a merge, `commit.rs`);
        // forge's pinned variables are applied after, so nothing overrides them.
        for (k, v) in &self.envs {
            cmd.env(k, v);
        }
        cmd.env("HOME", &config.home)
            .env("GIT_CONFIG_GLOBAL", config.home.join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            // Replace refs could make a reviewed SHA show other content.
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            // Pathspec magic (`:/`, `:(glob)`) could escape a scoped path.
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("LC_ALL", "C")
            .env("LANG", "C");
        // Without an explicit directory git runs in forge's own home, never in
        // the server's inherited working directory.
        let cwd = self.cwd.as_deref().unwrap_or(&config.home);
        if let Some(dir) = &self.git_dir {
            cmd.env("GIT_DIR", dir);
        } else if let Some(parent) = cwd.parent() {
            // Ceilings are directories git must not move *up into*: stop at the
            // working directory itself.
            cmd.env("GIT_CEILING_DIRECTORIES", parent);
        }
        cmd.args(self.argv());
        cmd.current_dir(cwd);
        cmd.stdin(if stream || self.wants_stdin() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
        cmd
    }

    fn wants_stdin(&self) -> bool {
        #[cfg(test)]
        if self.hold_stdin {
            return true;
        }
        self.stdin.is_some()
    }

    pub(crate) fn fail(&self, code: ErrorCode) -> ForgeError {
        ForgeError::new(code).with_context("subcommand", self.subcommand)
    }

    fn timed_out(&self) -> ForgeError {
        self.fail(ErrorCode::GitTimeout)
            .with_context("kind", "total")
            .with_context("timeout_ms", self.total_timeout().as_millis())
    }

    /// Run to completion and capture stdout.
    ///
    /// Non-zero exit → `FG-GIT-0003`, timeout → `FG-GIT-0002` (child killed and
    /// reaped), stdout over the cap → `FG-GIT-0006`, no free slot → `FG-GIT-0004`,
    /// binary not runnable → `FG-GIT-0001`.
    pub async fn output(self) -> Result<GitOutput, ForgeError> {
        let cap = self.git.config().max_output_bytes;
        self.capture(cap, false, &[0]).await.map(|c| c.output)
    }

    /// Run and keep at most `cap` bytes of stdout (never more than
    /// `max_output_bytes`). More output is not an error: git is killed and
    /// reaped as soon as the cap is passed, and the result says
    /// `truncated = true` (the browse limits, M2 MR7). A killed git that
    /// cannot be confirmed reaped is FG-GIT-0003 `reason=stopped_early`
    /// with `reap_failed`.
    pub(crate) async fn output_truncated(
        self,
        cap: usize,
    ) -> Result<(GitOutput, bool), ForgeError> {
        let cap = cap.min(self.git.config().max_output_bytes);
        self.capture(cap, true, &[0])
            .await
            .map(|c| (c.output, c.truncated))
    }

    /// Run like [`Self::output_truncated`], but an exit code in `accepted`
    /// is a result, not a failure (M3 R2, ADR-0024 §3: `merge-tree
    /// --write-tree` exits 1 on a conflict, `merge-base` 1 when there is no
    /// answer). The result carries the exit code and keeps stdout; any
    /// other code is still `FG-GIT-0003`, and a run ended by a signal is
    /// never accepted. When the cap stops git early the exit code is
    /// unknown (`exit_code: None`, `truncated: true`): the caller decides
    /// what an overflow means.
    pub(crate) async fn output_accepting(
        self,
        cap: usize,
        accepted: &[i32],
    ) -> Result<Captured, ForgeError> {
        let cap = cap.min(self.git.config().max_output_bytes);
        self.capture(cap, true, accepted).await
    }

    /// The one capture loop. `truncate`: an overflow is a truncated result
    /// (git killed and reaped) instead of `FG-GIT-0006`. `accepted`: the
    /// exit codes that are results (`[0]` for every plain run).
    async fn capture(
        mut self,
        max_out: usize,
        truncate: bool,
        accepted: &[i32],
    ) -> Result<Captured, ForgeError> {
        if self.option_like_value {
            // A forge bug, never user input (user input cannot reach arg_owned).
            return Err(self
                .fail(ErrorCode::Internal)
                .with_context("reason", "option_like_generated_value"));
        }
        let git = self.git.clone(); // clone: Arc handle; `self` is used mutably below
        let config = git.config();
        let _permit = match tokio::time::timeout(
            config.acquire_timeout,
            Arc::clone(&git.slots).acquire_owned(),
        )
        .await
        {
            Err(_) => return Err(self.fail(ErrorCode::GitBusy)),
            // A closed semaphore is a bug, not load.
            Ok(Err(e)) => return Err(self.fail(ErrorCode::Internal).with_source(e)),
            Ok(Ok(permit)) => permit,
        };

        let started = Instant::now();
        // One deadline for the whole run (I/O and the final wait together).
        let deadline = tokio::time::Instant::now() + self.total_timeout();
        let mut cmd = self.build(false);
        if self.supervise_tree {
            crate::process_tree::configure(&mut cmd);
        }
        let mut child = cmd.spawn().map_err(|e| {
            self.fail(ErrorCode::GitUnavailable)
                .with_context("reason", "spawn_failed")
                .with_context("git_bin", config.bin.display())
                .with_source(e)
        })?;
        crate::metrics::spawned(self.subcommand, "captured");
        // Dropped with this future (a cancelled job), the tree is killed
        // (`Drop for ProcessTree`); released once git exited by itself.
        let tree = if self.supervise_tree {
            match ProcessTree::attach(&child) {
                Ok(tree) => Some(tree),
                Err(e) => {
                    let reaped = reap(&mut child).await;
                    return Err(with_reap(
                        self.fail(ErrorCode::GitUnavailable)
                            .with_context("reason", "process_tree_failed")
                            .with_source(e),
                        reaped,
                    ));
                }
            }
        } else {
            None
        };

        let stdin_pipe = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let input = self.stdin.take();
        #[cfg(test)]
        let hold = self.hold_stdin;
        #[cfg(not(test))]
        let hold = false;

        let write = async move {
            let Some(mut pipe) = stdin_pipe else {
                return Ok::<(), io::Error>(());
            };
            if hold {
                // Keep the pipe open forever; only the timeout ends this.
                std::future::pending::<()>().await;
            }
            if let Some(data) = input {
                ignore_broken_pipe(pipe.write_all(&data).await)?;
                ignore_broken_pipe(pipe.shutdown().await)?;
            }
            Ok(())
        };
        // The child and the tree are shared by the readers (the cap kills)
        // and, for a supervised run, the leader watcher; every lock is a
        // short synchronous call, never held across an await.
        let child_cell = std::sync::Mutex::new(child);
        let tree_cell = std::sync::Mutex::new(tree);
        let supervised = self.supervise_tree;
        let io = async {
            let out = async {
                let r = read_capped(stdout, max_out).await;
                if matches!(r, Ok((_, true))) {
                    // Over the cap: stop git now. Otherwise it blocks writing to
                    // the undrained pipe, stderr never closes and the run would
                    // wait for the full timeout while holding a slot. A
                    // supervised run loses its helpers with it, at once.
                    kill_tree(&mut lock_cell(&tree_cell));
                    let _ = lock_cell(&child_cell).start_kill(); // ignore: reaped below
                }
                r
            };
            tokio::join!(write, out, read_capped(stderr, MAX_STDERR_BYTES))
        };
        let watched = async {
            tokio::select! {
                done = io => done,
                () = watch_leader(&child_cell, &tree_cell), if supervised => {
                    // `watch_leader` never ends; `select!` needs a value.
                    std::future::pending().await
                }
            }
        };
        let ran = tokio::time::timeout_at(deadline, watched).await;
        let mut child = child_cell
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut tree = tree_cell
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Ok((write_res, out_res, err_res)) = ran else {
            // The group is stopped (SIGTERM, then SIGKILL after the grace)
            // while the leader is still unreaped (its id cannot have been
            // reused), then the leader is reaped.
            let stop = stop_tree(&mut tree).await;
            let reaped = reap(&mut child).await;
            return Err(with_reap(stop.attach(self.timed_out()), reaped));
        };
        let (stderr_bytes, _) = err_res.unwrap_or_default();
        let stderr_head = stderr_head(&stderr_bytes);

        let (stdout_bytes, overflow) = match out_res {
            Ok(r) => r,
            Err(e) => {
                kill_tree(&mut tree);
                let reaped = reap(&mut child).await;
                return Err(with_reap(
                    self.fail(ErrorCode::GitProcessFailed).with_source(e),
                    reaped,
                ));
            }
        };
        if overflow {
            kill_tree(&mut tree);
        }
        if overflow && truncate {
            // Enough read: git was killed at the cap; confirm it is gone.
            return match reap(&mut child).await {
                Ok(()) => Ok(Captured {
                    output: GitOutput {
                        stdout: stdout_bytes,
                    },
                    truncated: true,
                    exit_code: None,
                    stderr: stderr_head,
                }),
                Err(failure) => Err(failure.attach(
                    self.fail(ErrorCode::GitProcessFailed)
                        .with_context("reason", "stopped_early"),
                )),
            };
        }
        if overflow {
            let reaped = reap(&mut child).await;
            return Err(with_reap(
                self.fail(ErrorCode::GitOutputTooLarge)
                    .with_context("max_output_bytes", max_out),
                reaped,
            ));
        }

        // A supervised leader's exit is first observed without reaping it
        // (Unix): after a failure its group is killed while the id is still
        // taken, so helpers it left behind never outlive it.
        if let Some(t) = tree.as_mut() {
            match t.wait_leader(deadline).await {
                Some(Ok(true)) | Some(Err(_)) => {}
                Some(Ok(false)) => t.kill(),
                None => {
                    let stop = stop_tree(&mut tree).await;
                    let reaped = reap(&mut child).await;
                    return Err(with_reap(stop.attach(self.timed_out()), reaped));
                }
            }
        }
        let status = match tokio::time::timeout_at(deadline, child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(e)) => {
                return Err(self
                    .fail(ErrorCode::GitProcessFailed)
                    .with_context("stderr", stderr_head)
                    .with_source(e))
            }
            Err(_) => {
                let stop = stop_tree(&mut tree).await;
                let reaped = reap(&mut child).await;
                return Err(with_reap(stop.attach(self.timed_out()), reaped));
            }
        };
        if let Some(t) = tree.as_mut() {
            if status.success() || cfg!(unix) {
                // git exited by itself and has waited for its helpers; or
                // (Unix) the leader is reaped now: its group id may be
                // reused, so it is never signalled after this point — a
                // failed leader's group was killed above while it was
                // still a zombie (re-review MEDIUM).
                t.release();
            } else {
                // Windows: closing the job ends any helper left behind
                // (the job does not depend on the pid).
                t.kill();
            }
        }
        let exit_code = status
            .code()
            .map_or_else(|| "signal".to_string(), |c| c.to_string());
        tracing::debug!(
            target: "forge_git::exec",
            subcommand = self.subcommand,
            duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            exit_code = %exit_code,
            "git.exec"
        );

        // A signal (no code) is never a result.
        let code = status.code().filter(|c| accepted.contains(c));
        let Some(code) = code else {
            return Err(self
                .fail(ErrorCode::GitProcessFailed)
                .with_context("exit_code", exit_code)
                .with_context("stderr", stderr_head));
        };
        if let Err(e) = write_res {
            // git ended but did not receive all input: not a result.
            return Err(self.fail(ErrorCode::GitProcessFailed).with_source(e));
        }
        Ok(Captured {
            output: GitOutput {
                stdout: stdout_bytes,
            },
            truncated: false,
            exit_code: Some(code),
            stderr: stderr_head,
        })
    }
}

/// Kill a supervised run's whole tree (no-op for a plain captured run).
fn kill_tree(tree: &mut Option<ProcessTree>) {
    if let Some(t) = tree.as_mut() {
        t.kill();
    }
}

/// How long the pipes may stay open after a supervised leader exited
/// before its tree is killed (a helper that inherited stdout / stderr would
/// otherwise hold the capture until the step's deadline).
pub(crate) const LINGER: Duration = Duration::from_secs(2);

/// Lock a cell shared inside one capture (short synchronous use only); a
/// poisoned lock still hands out its value (a panic elsewhere must not
/// leave git running).
fn lock_cell<T>(cell: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    cell.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A supervised run's leader watcher (never returns): once the leader has
/// exited — observed without reaping it on Unix (`waitid(WNOWAIT)`), with
/// `try_wait` on Windows (the Job Object does not need the pid) — the
/// pipes get [`LINGER`] to close; a helper still holding them is then
/// killed with the tree, so the capture ends instead of waiting for the
/// deadline. A normal git closes its pipes at exit and the reads finish
/// first.
async fn watch_leader(
    child: &std::sync::Mutex<tokio::process::Child>,
    tree: &std::sync::Mutex<Option<ProcessTree>>,
) {
    loop {
        #[cfg(unix)]
        let exited = {
            let _ = child;
            matches!(
                lock_cell(tree).as_ref().map(ProcessTree::peek_leader),
                Some(Ok(Some(_)))
            )
        };
        #[cfg(windows)]
        let exited = matches!(lock_cell(child).try_wait(), Ok(Some(_)));
        if exited {
            tokio::time::sleep(LINGER).await;
            kill_tree(&mut lock_cell(tree));
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// How long a supervised run gets after `SIGTERM` before `SIGKILL`.
pub(crate) const TERM_GRACE: Duration = Duration::from_secs(5);

/// How a timed-out run was stopped ([`stop_tree`]).
#[derive(Debug, Clone, Copy)]
struct Stopped {
    /// `term` (the leader exited within the grace after SIGTERM), `kill`
    /// (SIGKILL / the Job Object closed: git could not clean up) or `none`
    /// (a plain captured run: only the leader was killed).
    how: &'static str,
    /// When the kill was sent (`how = kill` only). Deliberately not later
    /// (e.g. when the leader is seen gone): `maintenance` removes a
    /// `packed-refs.lock` stamped up to this time, and every millisecond
    /// after the kill is time another writer could have taken that lock.
    killed_at: Option<std::time::SystemTime>,
}

impl Stopped {
    /// `stop` and, after a kill, `killed_at_unix_ms` in the error context
    /// (`maintenance::StepEnd::of` reads them). The milliseconds are rounded
    /// **up**: file times can be finer than a millisecond, and a lock our git
    /// wrote in the kill's last millisecond must not look newer than the kill.
    fn attach(self, err: ForgeError) -> ForgeError {
        let err = err.with_context("stop", self.how);
        match self
            .killed_at
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        {
            Some(at) => err.with_context("killed_at_unix_ms", ceil_millis(at)),
            None => err,
        }
    }
}

/// `d` in whole milliseconds, rounded up.
pub(crate) fn ceil_millis(d: Duration) -> u128 {
    d.as_nanos().div_ceil(1_000_000)
}

/// Stop a supervised run's tree at a timeout: `SIGTERM` to the group (git
/// removes its lock files on it), up to [`TERM_GRACE`] for the leader to
/// exit (watched without reaping it), then `SIGKILL` to the group either
/// way (helpers that ignored the signal). Windows and plain runs: killed at
/// once. The leader that exited within the grace is `term` (git cleaned
/// up); otherwise `kill`, with the time the kill was sent.
async fn stop_tree(tree: &mut Option<ProcessTree>) -> Stopped {
    let Some(t) = tree.as_mut() else {
        return Stopped {
            how: "none",
            killed_at: None,
        };
    };
    if t.terminate() {
        let until = tokio::time::Instant::now() + TERM_GRACE;
        if matches!(t.wait_leader(until).await, Some(Ok(_))) {
            // Helpers that ignored the signal still go.
            t.kill();
            return Stopped {
                how: "term",
                killed_at: None,
            };
        }
    }
    let killed_at = std::time::SystemTime::now();
    t.kill();
    Stopped {
        how: "kill",
        killed_at: Some(killed_at),
    }
}

#[cfg(test)]
#[path = "command_tests.rs"]
mod tests;
