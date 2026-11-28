//! `[review]`: merge requests (M3 R2, ADR-0024 §3).
//!
//! `review.mergeability_fanout_max` (default 50, at least 1, at most 500):
//! one push to a target branch enqueues the mergeability check for at most
//! this many open merge requests targeting it (those auto-merge waits on
//! the oldest first, then the most recently updated; ADR-0037 Amendment
//! 2026-11-28). The others are marked `unchecked` (their merge stays blocked on
//! `mergeability_unknown`, never "mergeable") and the overflow is logged
//! once (`forge.review.mergeability_deferred`); their next push, retarget
//! or reopen checks them again. 500 matches the version job's own fan-out
//! cap (`MAX_REFRESH_FANOUT`).
//!
//! `review.check_run_retention_days` (default 180, 30 ..= 3650): the worker
//! deletes check runs (with their annotations) last updated more than this
//! many days ago, except the current head of an open merge request
//! (forge-db `checks::expire_old_runs`).
//!
//! `review.worker_job_concurrency` (1 ..= 16; default 4, but at most half
//! of `database.write_max_connections`): how many jobs `forge worker`'s
//! main job runner runs at once (merge load test 2026-11-17, F2). Each
//! kind has its own cap besides (forge-cli `worker::jobs::KIND_CAPS`). A
//! set value above half the write pool is `FG-SYS-0002`
//! (`reason=above_half_write_pool`): every other worker task needs the
//! pool too.
//!
//! `review.worker_prepare_slots` (0 ..= 8; default 1, but at most what
//! half the write pool leaves beside `review.worker_job_concurrency`):
//! extra job slots of `forge worker` that run ONLY `merge_request.prepare`
//! (merge load test 2026-11-28 §7, ADR-0037 Amendment 2026-11-28: a new
//! merge request's prepare job waited p50 98 s for a slot while it took
//! 1.7 s, the slots busy with the mergeability checks of every landing).
//! A reserved slot is not counted against prepare's cap of the general
//! slots, so at least this many prepare jobs can always run. The
//! concurrency and the slots together are at most half the write pool: a
//! set value above what is left is `FG-SYS-0002`
//! (`reason=above_half_write_pool`); when the concurrency is unset its
//! default yields to a set slot count (at least 1). `0` turns the lane
//! off.
//!
//! `review.mergeability_coalesce_ms` (0 ..= 60000; default 1000): a target
//! push's mergeability checks are ready this long after the push (unless
//! the queued check of an older request they replace was due sooner), so
//! the landings within the window leave ONE check per merge request,
//! against the newest tip, instead of a check claimed at once and run again
//! after the next landing (merge load test 2026-11-28 §7). `0`: ready at
//! once, as before.
//!
//! `review.path_filter` (default `true`; `true` or `false`): a landing
//! re-checks only the open merge requests whose changed paths may interact
//! with what landed, and carries the result of the others forward to the
//! new target tip (plan 18 S4, ADR-0037 (c)). `false` is the kill switch:
//! no path set is computed, stored or sent, and every landing re-checks
//! every open merge request of the target, as before S4.
//!
//! `review.paths_max` (default 5000, 1 ..= 20000): the most files (and
//! directories) a changed-path set may list. A larger change has an
//! incomplete set and is always checked again.
//!
//! A value outside its range is `FG-SYS-0002` at load time.

use forge_errors::ForgeError;

use super::{invalid, unsigned};

const FANOUT_KEY: &str = "review.mergeability_fanout_max";
const RETENTION_KEY: &str = "review.check_run_retention_days";
const CONCURRENCY_KEY: &str = "review.worker_job_concurrency";
const PREPARE_SLOTS_KEY: &str = "review.worker_prepare_slots";
const COALESCE_KEY: &str = "review.mergeability_coalesce_ms";
const PATH_FILTER_KEY: &str = "review.path_filter";
const PATHS_MAX_KEY: &str = "review.paths_max";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewConfig {
    /// `review.mergeability_fanout_max`.
    pub mergeability_fanout_max: u32,
    /// `review.check_run_retention_days`.
    pub check_run_retention_days: u32,
    /// `review.worker_job_concurrency` (resolved by [`Self::load`] only:
    /// the default is cut to half the write pool and a set value above it
    /// is refused there; `Default` and a hand-built value are not checked
    /// against any pool).
    pub worker_job_concurrency: u32,
    /// `review.worker_prepare_slots` (resolved by [`Self::load`] like the
    /// concurrency: within half the write pool together with it).
    pub worker_prepare_slots: u32,
    /// `review.mergeability_coalesce_ms`.
    pub mergeability_coalesce_ms: u32,
    /// `review.path_filter` (`false`: the kill switch of the path-aware
    /// mergeability).
    pub path_filter: bool,
    /// `review.paths_max`.
    pub paths_max: u32,
}

impl Default for ReviewConfig {
    fn default() -> Self {
        Self {
            mergeability_fanout_max: Self::DEFAULT_MERGEABILITY_FANOUT_MAX,
            check_run_retention_days: Self::DEFAULT_CHECK_RUN_RETENTION_DAYS,
            worker_job_concurrency: Self::DEFAULT_WORKER_JOB_CONCURRENCY,
            worker_prepare_slots: Self::DEFAULT_WORKER_PREPARE_SLOTS,
            mergeability_coalesce_ms: Self::DEFAULT_MERGEABILITY_COALESCE_MS,
            path_filter: Self::DEFAULT_PATH_FILTER,
            paths_max: Self::DEFAULT_PATHS_MAX,
        }
    }
}

impl ReviewConfig {
    pub const DEFAULT_MERGEABILITY_FANOUT_MAX: u32 = 50;
    pub const MIN_MERGEABILITY_FANOUT_MAX: u32 = 1;
    pub const MAX_MERGEABILITY_FANOUT_MAX: u32 = 500;
    pub const DEFAULT_CHECK_RUN_RETENTION_DAYS: u32 = 180;
    pub const MIN_CHECK_RUN_RETENTION_DAYS: u32 = 30;
    pub const MAX_CHECK_RUN_RETENTION_DAYS: u32 = 3650;
    pub const DEFAULT_WORKER_JOB_CONCURRENCY: u32 = 4;
    pub const MAX_WORKER_JOB_CONCURRENCY: u32 = 16;
    pub const DEFAULT_WORKER_PREPARE_SLOTS: u32 = 1;
    pub const MAX_WORKER_PREPARE_SLOTS: u32 = 8;
    pub const DEFAULT_MERGEABILITY_COALESCE_MS: u32 = 1000;
    pub const MAX_MERGEABILITY_COALESCE_MS: u32 = 60_000;
    pub const DEFAULT_PATH_FILTER: bool = true;
    pub const DEFAULT_PATHS_MAX: u32 = 5000;
    pub const MIN_PATHS_MAX: u32 = 1;
    /// The table's constraint and `merge_paths::PATHS_MAX_LIMIT`.
    pub const MAX_PATHS_MAX: u32 = 20_000;

    /// The cap of a changed-path set when the path filter is on; `None`
    /// when it is off (nothing is computed, stored or sent).
    pub fn path_filter_max(&self) -> Option<usize> {
        self.path_filter
            .then(|| usize::try_from(self.paths_max).unwrap_or(usize::MAX))
    }

    /// `review.mergeability_coalesce_ms` as a duration (zero: no window).
    pub fn mergeability_coalesce(&self) -> std::time::Duration {
        std::time::Duration::from_millis(u64::from(self.mergeability_coalesce_ms))
    }

    /// `write_max_connections`: `database.write_max_connections` (the
    /// worker's job runs share that pool with its other tasks).
    pub(super) fn load<'a>(
        get: impl Fn(&str) -> Option<&'a str>,
        write_max_connections: u32,
    ) -> Result<Self, ForgeError> {
        let fanout = unsigned(&get, FANOUT_KEY, Self::DEFAULT_MERGEABILITY_FANOUT_MAX)?;
        if fanout < Self::MIN_MERGEABILITY_FANOUT_MAX {
            return Err(invalid(FANOUT_KEY, "below_min"));
        }
        if fanout > Self::MAX_MERGEABILITY_FANOUT_MAX {
            return Err(invalid(FANOUT_KEY, "above_max"));
        }
        let days = unsigned(&get, RETENTION_KEY, Self::DEFAULT_CHECK_RUN_RETENTION_DAYS)?;
        if days < Self::MIN_CHECK_RUN_RETENTION_DAYS {
            return Err(invalid(RETENTION_KEY, "below_min"));
        }
        if days > Self::MAX_CHECK_RUN_RETENTION_DAYS {
            return Err(invalid(RETENTION_KEY, "above_max"));
        }
        let half_pool = (write_max_connections / 2).max(1);
        let prepare_slots = match get(PREPARE_SLOTS_KEY) {
            None => None,
            Some(_) => {
                let n = unsigned(&get, PREPARE_SLOTS_KEY, Self::DEFAULT_WORKER_PREPARE_SLOTS)?;
                if n > Self::MAX_WORKER_PREPARE_SLOTS {
                    return Err(invalid(PREPARE_SLOTS_KEY, "above_max"));
                }
                Some(n)
            }
        };
        let concurrency = match get(CONCURRENCY_KEY) {
            // A set slot count takes its place first (at least one general
            // slot remains).
            None => Self::DEFAULT_WORKER_JOB_CONCURRENCY
                .min(half_pool.saturating_sub(prepare_slots.unwrap_or(0)))
                .max(1),
            Some(_) => {
                let n = unsigned(&get, CONCURRENCY_KEY, Self::DEFAULT_WORKER_JOB_CONCURRENCY)?;
                if n < 1 {
                    return Err(invalid(CONCURRENCY_KEY, "below_min"));
                }
                if n > Self::MAX_WORKER_JOB_CONCURRENCY {
                    return Err(invalid(CONCURRENCY_KEY, "above_max"));
                }
                if n > half_pool {
                    return Err(invalid(CONCURRENCY_KEY, "above_half_write_pool"));
                }
                n
            }
        };
        let left = half_pool.saturating_sub(concurrency);
        let prepare_slots = match prepare_slots {
            None => Self::DEFAULT_WORKER_PREPARE_SLOTS.min(left),
            Some(n) if n > left => {
                return Err(invalid(PREPARE_SLOTS_KEY, "above_half_write_pool"));
            }
            Some(n) => n,
        };
        let coalesce = unsigned(&get, COALESCE_KEY, Self::DEFAULT_MERGEABILITY_COALESCE_MS)?;
        if coalesce > Self::MAX_MERGEABILITY_COALESCE_MS {
            return Err(invalid(COALESCE_KEY, "above_max"));
        }
        let path_filter = match get(PATH_FILTER_KEY) {
            None => Self::DEFAULT_PATH_FILTER,
            Some("true") => true,
            Some("false") => false,
            Some(_) => return Err(invalid(PATH_FILTER_KEY, "invalid")),
        };
        let paths_max = unsigned(&get, PATHS_MAX_KEY, Self::DEFAULT_PATHS_MAX)?;
        if paths_max < Self::MIN_PATHS_MAX {
            return Err(invalid(PATHS_MAX_KEY, "below_min"));
        }
        if paths_max > Self::MAX_PATHS_MAX {
            return Err(invalid(PATHS_MAX_KEY, "above_max"));
        }
        Ok(Self {
            mergeability_fanout_max: fanout,
            check_run_retention_days: days,
            worker_job_concurrency: concurrency,
            worker_prepare_slots: prepare_slots,
            mergeability_coalesce_ms: coalesce,
            path_filter,
            paths_max,
        })
    }
}
