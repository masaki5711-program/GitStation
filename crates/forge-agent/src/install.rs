//! Installing an export into a working tree (plan 16 §10.2, §11.3 P2):
//! what `gstn agent install` may write, decided before anything is written.
//! Pure: the caller reads the files and writes the plan.
//!
//! [`plan_install`] takes the export's files (its lock included), the
//! files already at the export's targets and at the current lock's paths,
//! and the current `.gitstation/agent.lock.json` (if any). A target that
//! already exists is written only when
//!
//! - its bytes are already the export's (nothing to write), or
//! - the current lock manages it (a part's file; the lock file itself)
//!   **and** it is unchanged against that lock (`verify_lock`'s
//!   `file_changed`, merged JSON files included).
//!
//! Anything else — a hand-made file at a part's path, a `custom` file of
//! the lock, a managed file edited since it was installed, a lock that
//! does not parse — is `FG-AGENT-0022 InstallTargetConflict` and the plan
//! is refused **as a whole**: the caller writes nothing at all. A file the
//! current lock's parts install that the export no longer has is removed
//! under the same rule (an edited one is a conflict too). `custom` files
//! stay where they are.
//!
//! A committed lock is input, not proof: an entry outside the install area
//! (`check_install_path`) or whose digest cannot be checked is
//! `lock_unreadable` and is never written over or removed.

use std::collections::{BTreeMap, BTreeSet};

use forge_errors::ErrorCode;

use crate::lock::LOCK_PATH;
use crate::{case_key, check_install_path, verify_lock, KeyRing, Lock, Problem};

/// What an install writes and removes (each by the export's spelling).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallPlan {
    /// The files to write: new ones and managed, unchanged ones that differ.
    pub writes: Vec<(String, Vec<u8>)>,
    /// The current lock's part files the export no longer has (unchanged).
    pub removes: Vec<String>,
    /// Targets that already hold the export's bytes.
    pub unchanged: usize,
}

fn conflict(reason: &'static str, path: &str) -> Problem {
    Problem::about(ErrorCode::InstallTargetConflict, reason, path)
}

/// The plan of installing `export` (path → bytes, its lock included) over
/// `present` (path → bytes of every file that exists at an export target
/// or at a path of the current lock; the current lock itself at
/// [`LOCK_PATH`]). Errors: every conflict (module docs).
pub fn plan_install(
    export: &BTreeMap<String, Vec<u8>>,
    present: &BTreeMap<String, Vec<u8>>,
) -> Result<InstallPlan, Vec<Problem>> {
    let mut problems = Vec::new();
    // The current lock: what it manages, and which of those were edited.
    let current = present.get(LOCK_PATH).map(|b| Lock::parse(b));
    let (managed, changed): (BTreeSet<String>, BTreeSet<String>) = match &current {
        Some(Ok(lock)) => {
            // A committed lock is input, not proof: an entry outside the
            // install area is never managed (never written over, never
            // removed) and refuses the plan.
            let mut managed = BTreeSet::new();
            for f in lock.parts.iter().flat_map(|p| p.files.iter()) {
                if check_install_path(&f.path).is_ok() {
                    managed.insert(case_key(&f.path));
                } else {
                    problems.push(conflict("lock_unreadable", &f.path));
                }
            }
            // Only the files' bytes matter here (the signatures were the
            // previous install's to check): an empty ring. Fail closed: any
            // finding about a managed file but `file_missing` — edited bytes,
            // a digest that is not hex, a path listed twice — means the file
            // cannot be shown unchanged.
            let tree: BTreeMap<String, Vec<u8>> = present
                .iter()
                .filter(|(p, _)| p.as_str() != LOCK_PATH)
                .map(|(p, b)| (p.clone(), b.clone())) // clone: the check reads its own tree
                .collect();
            let mut changed = BTreeSet::new();
            for p in verify_lock(lock, &KeyRing::default(), &tree).problems {
                let Some(subject) = p.subject else { continue };
                let key = case_key(&subject);
                if p.reason == "file_missing" || !managed.contains(&key) {
                    continue;
                }
                if p.reason != "file_changed" {
                    problems.push(conflict("lock_unreadable", &subject));
                }
                changed.insert(key);
            }
            (managed, changed)
        }
        Some(Err(_)) => {
            problems.push(conflict("lock_unreadable", LOCK_PATH));
            (BTreeSet::new(), BTreeSet::new())
        }
        None => (BTreeSet::new(), BTreeSet::new()),
    };
    let present_by_key: BTreeMap<String, (&String, &Vec<u8>)> =
        present.iter().map(|(p, b)| (case_key(p), (p, b))).collect();
    let mut plan = InstallPlan::default();
    let mut targets = BTreeSet::new();
    for (path, bytes) in export {
        let key = case_key(path);
        targets.insert(key.clone()); // clone: both sets keep it
        match present_by_key.get(&key) {
            None => plan.writes.push((path.clone(), bytes.clone())), // clone: the plan owns it
            Some((_, now)) if *now == bytes => plan.unchanged += 1,
            Some((spelled, _)) => {
                let owned =
                    (path == LOCK_PATH && matches!(current, Some(Ok(_)))) || managed.contains(&key);
                if !owned {
                    problems.push(conflict("unmanaged_target", spelled));
                } else if changed.contains(&key) {
                    problems.push(conflict("locally_modified", spelled));
                } else {
                    plan.writes.push((path.clone(), bytes.clone())); // clone: as above
                }
            }
        }
    }
    // The current lock's part files the export drops.
    for key in managed.difference(&targets) {
        let Some((spelled, _)) = present_by_key.get(key) else {
            continue;
        };
        if changed.contains(key) {
            problems.push(conflict("locally_modified", spelled));
        } else {
            plan.removes.push((*spelled).clone()); // clone: the plan owns it
        }
    }
    if problems.is_empty() {
        Ok(plan)
    } else {
        Err(problems)
    }
}
