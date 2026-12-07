//! forge-git: the only place forge runs `git` (CLAUDE.md §3-5).
//!
//! - [`Git`] owns the git binary path, the scrubbed environment, timeouts and
//!   the concurrency limit; every subprocess goes through [`Git::command`].
//! - [`version`] enforces the minimum git version (2.38).
//! - [`storage`] derives repository paths from `RepoId` only (ADR-0009) and
//!   creates bare repositories (marked with a provision token; a retry adopts
//!   only its own marked repository).
//! - [`GitCommand::spawn_stream`] runs git as a stream (Smart HTTP): separate
//!   slot pool, per-principal cap, idle and total timeouts, process-tree kill.
//! - [`smart_http`] builds upload-pack / receive-pack with fixed `-c` sets;
//!   [`pkt_line`] frames packets and side-band; [`gzip`] decodes request
//!   bodies with a decompressed-size cap.
//! - [`upload_request`] reads an upload-pack request (command, wants) and
//!   [`Git::check_wants`] checks every want is reachable from a ref before
//!   upload-pack starts (ADR-0007 option (a)).
//! - [`receive_request`] reads a receive-pack request's command section,
//!   [`receive_report`] reads / rewrites receive-pack's report and builds
//!   forge's in-band refusal, [`Git::fast_forwards`] / [`Git::new_commits`]
//!   classify a push's updates and list their commits (M1 phase 9 MR4).
//! - [`browse`] reads a repository for the browse API and the raw /
//!   archive routes (M2 MR7): refs (cached, dropped on push), resolution of
//!   a ref and a path, trees, blobs, raw files and archives, with caps,
//!   timeouts and a per-repository limit.
//! - [`hidden_refs`] names the merge request refs (`refs/merge-requests/…`,
//!   M3 R1b) that Smart HTTP hides and the want check leaves out;
//!   [`Git::read_refs`] / [`Git::update_refs`] read and write them
//!   (`update-ref --stdin` in one transaction, hooks pinned empty).
//! - [`commit`] writes a merge's commit (`commit-tree`, the identity in the
//!   environment, the message on stdin; M3 R4) and tells a locked ref.
//! - [`file_commit`] writes one file as a commit on a parent without a
//!   working tree (the simple editor E1: blob, temporary index, tree,
//!   commit; the caller moves the ref like a push).
//! - [`mergeability`] runs the trial merge of a merge request
//!   (`merge-tree --write-tree`, M3 R2) and the `merge-base` questions
//!   (exit 1 is an answer there, `GitCommand::output_accepting`).
//! - [`maintenance`] runs the steps of the repository maintenance job
//!   (M3 O3): gc with a prune grace, pack-refs, commit-graph, fsck and the
//!   object / ref counts, each bounded and killed with its process tree.
//! - [`push_hook`] / [`push_scan`] / [`secret_scan`] are the push checks
//!   (M3 X8): the pre-receive hook serve arms per push, the scan of what a
//!   push brings inside git's quarantine (blob sizes, secrets) and the
//!   secret patterns.
//! - [`refs_cache`] keeps, per repository, which branches exist (plan 18
//!   S8): one shared `for-each-ref` for any number of merge request
//!   creates, "exists" from the snapshot and "missing" only from git
//!   ([`browse::Browser::require_branch`]). Names only, never a commit id.
//! - [`batched`] asks one question of many pairs in one git process
//!   (`diff-tree --stdin`, `merge-tree --stdin`, one `rev-list --parents`
//!   walk; plan 18 S10 leftover): the merge queue's build and landing.

// M4 C14: the git side of the deterministic autofix.
pub mod autofix;
mod batch;
pub mod batched;
pub mod browse;
mod command;
pub mod commit;
mod config;
mod diff_memo;
pub mod file_commit;
pub mod gate;
pub mod gzip;
pub mod hidden_refs;
pub mod maintenance;
mod merge_base_memo;
pub mod merge_result;
pub mod mergeability;
mod metrics;
pub mod mirror;
pub mod pkt_line;
mod process;
mod process_tree;
mod push_check;
pub mod push_hook;
pub mod push_introduced;
pub mod push_scan;
pub mod receive_report;
pub mod receive_request;
mod redact;
mod ref_snapshot;
mod refs;
pub mod refs_cache;
pub mod revert;
pub mod review_changes;
pub mod review_inputs;
mod revision;
pub mod risk_inputs;
pub mod secret_scan;
pub mod smart_http;
pub mod storage;
mod stream;
// Plan 16 §11.2 P1: annotated tags (`git mktag`).
pub mod tag;
/// A git that never answers, for tests that need a certain timeout (this
/// crate's and, with `test-support`, other crates' tests).
#[cfg(any(test, feature = "test-support"))]
pub mod test_git;
pub mod upload_request;
pub mod version;
mod want_check;

pub use command::{Git, GitCommand, GitConfig, GitOutput};
pub use metrics::{counting_spawns, git_spawns, scoped_git_spawns};
pub use push_check::{Ancestry, CommitList, CommitQuery};
pub use ref_snapshot::{RefSnapshot, SnapshotRef};
pub use refs::{MergeQueueRef, PipelineRef, RefChange, RefUpdateResult};
pub use refs_cache::{BranchAnswer, BranchSnapshot, RefSnapshotCache};
pub use revision::Revision;
pub use storage::{Provisioned, Removal, StorageRoot};
pub use stream::{GitStdin, GitStdout, GitStream, StreamEnded, StreamStats};
pub use version::GitVersion;

/// The error context key of a busy refusal (`FG-GIT-0004`) that a client
/// may retry after this many whole seconds; forge-web answers it as
/// `Retry-After` on the 503 (load test F1 / F4, 2026-11-17).
pub const RETRY_AFTER_CONTEXT: &str = "retry_after_s";
pub use want_check::{WantCheck, WantLimits};
