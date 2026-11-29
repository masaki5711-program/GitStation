//! The merge bases a [`crate::Git`] handle (and its clones) already asked
//! git for (merge load test 2026-11-29 §11, ADR-0037 Amendment 2026-11-29
//! c): a version's prepare asked for the same merge base of (target tip,
//! head) four times — the version's bases, the mergeability check, risk and
//! the conflict scan.
//!
//! Two commit ids name their whole history (a commit's id covers its
//! parents), so the merge bases of `a` and `b` in one repository never
//! change: an answer is kept and never goes stale. Only answers are kept —
//! a failure (a timeout, a missing object) is asked again. The key is the
//! repository's directory and the pair in its order (the order is part of
//! the question: with several bases, git's pick may follow it). Bounded:
//! past [`MAX_PAIRS`] the oldest pair is dropped first. Two callers that
//! miss the same pair at once both ask git (the same answer; no wait on
//! each other). A repository restored or re-created in place may lack a
//! commit the memo still answers for: the caller's next git read of that
//! commit fails with its code; a worker restart forgets the memo.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use forge_core::ObjectId;

use crate::mergeability::MergeBases;

/// The most pairs kept (a few hundred bytes each).
pub(crate) const MAX_PAIRS: usize = 4096;

type Key = (PathBuf, ObjectId, ObjectId);

#[derive(Debug, Default)]
pub(crate) struct MergeBaseMemo {
    known: Mutex<Known>,
}

/// The answers, and their keys oldest first (the order they are dropped).
#[derive(Debug, Default)]
struct Known {
    answers: HashMap<Key, MergeBases>,
    order: VecDeque<Key>,
}

impl MergeBaseMemo {
    /// What `merge-base --all` said about `a` and `b` in `repo`, if asked.
    pub(crate) fn get(&self, repo: &Path, a: &ObjectId, b: &ObjectId) -> Option<MergeBases> {
        let known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        // clone: the key owns its parts (a lookup builds one)
        let key = (repo.to_path_buf(), a.clone(), b.clone());
        let hit = known.answers.get(&key).cloned(); // clone: the caller owns the answer
        if hit.is_some() {
            tracing::debug!(
                target: "forge_git",
                event = "forge.git.merge_base_remembered",
                a = a.as_str(),
                b = b.as_str(),
                "merge base answered from an earlier git call (no process started)"
            );
        }
        hit
    }

    /// The ONE merge base of `a` and `b` in `repo` (`Some(None)`: no
    /// common history), when an earlier `--all` answer for the pair, in
    /// either order, had at most one base (ADR-0037 Amendment 2026-11-29
    /// d). The set of merge bases does not depend on the order; only the
    /// pick among several might, so a pair with several is not answered
    /// here (`None`: ask git).
    pub(crate) fn unique(
        &self,
        repo: &Path,
        a: &ObjectId,
        b: &ObjectId,
    ) -> Option<Option<ObjectId>> {
        let known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        // clone: the keys own their parts (a lookup builds them)
        let forward = (repo.to_path_buf(), a.clone(), b.clone());
        let backward = (repo.to_path_buf(), b.clone(), a.clone());
        let hit = known
            .answers
            .get(&forward)
            .or_else(|| known.answers.get(&backward))
            .filter(|bases| !bases.several)
            .map(|bases| bases.best.clone()); // clone: the caller owns the answer
        if hit.is_some() {
            tracing::debug!(
                target: "forge_git",
                event = "forge.git.merge_base_remembered",
                a = a.as_str(),
                b = b.as_str(),
                unique = true,
                "merge base answered from an earlier git call (no process started)"
            );
        }
        hit
    }

    /// Keep git's answer for `a` and `b` in `repo`.
    pub(crate) fn put(&self, repo: &Path, a: &ObjectId, b: &ObjectId, bases: &MergeBases) {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        // clone: the memo owns its key and answer
        let key = (repo.to_path_buf(), a.clone(), b.clone());
        if known.answers.contains_key(&key) {
            return;
        }
        while known.answers.len() >= MAX_PAIRS {
            let Some(oldest) = known.order.pop_front() else {
                break;
            };
            known.answers.remove(&oldest);
        }
        known.order.push_back(key.clone()); // clone: the order and the map both hold it
        known.answers.insert(key, bases.clone());
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)] // tests may fail loudly

    use super::*;

    fn oid(c: char) -> ObjectId {
        ObjectId::parse(&c.to_string().repeat(40)).expect("oid")
    }

    #[test]
    fn a_single_base_answers_the_pair_in_either_order() {
        let memo = MergeBaseMemo::default();
        let repo = Path::new("repo");
        let one = MergeBases {
            best: Some(oid('a')),
            several: false,
        };
        memo.put(repo, &oid('b'), &oid('c'), &one);
        assert_eq!(
            memo.unique(repo, &oid('b'), &oid('c')),
            Some(Some(oid('a')))
        );
        assert_eq!(
            memo.unique(repo, &oid('c'), &oid('b')),
            Some(Some(oid('a')))
        );
        let unrelated = MergeBases {
            best: None,
            several: false,
        };
        memo.put(repo, &oid('d'), &oid('e'), &unrelated);
        assert_eq!(memo.unique(repo, &oid('e'), &oid('d')), Some(None));
        // Several bases: git's pick may follow the order; not answered.
        let several = MergeBases {
            best: Some(oid('a')),
            several: true,
        };
        memo.put(repo, &oid('1'), &oid('2'), &several);
        assert_eq!(memo.unique(repo, &oid('2'), &oid('1')), None);
        assert_eq!(memo.unique(repo, &oid('1'), &oid('2')), None);
        assert_eq!(memo.unique(Path::new("other"), &oid('b'), &oid('c')), None);
    }

    #[test]
    fn the_memo_drops_the_oldest_pair_past_its_bound() {
        let memo = MergeBaseMemo::default();
        let answer = MergeBases {
            best: Some(oid('a')),
            several: false,
        };
        let repo = Path::new("repo");
        memo.put(repo, &oid('b'), &oid('c'), &answer);
        assert_eq!(memo.get(repo, &oid('b'), &oid('c')), Some(answer.clone()));
        assert_eq!(
            memo.get(repo, &oid('c'), &oid('b')),
            None,
            "the order counts"
        );
        assert_eq!(memo.get(Path::new("other"), &oid('b'), &oid('c')), None);
        memo.put(repo, &oid('d'), &oid('c'), &answer);
        for i in 0..MAX_PAIRS - 1 {
            let id = ObjectId::parse(&format!("{i:040x}")).expect("oid");
            memo.put(repo, &id, &oid('c'), &answer);
        }
        assert_eq!(
            memo.get(repo, &oid('b'), &oid('c')),
            None,
            "the oldest dropped"
        );
        assert_eq!(
            memo.get(repo, &oid('d'), &oid('c')),
            Some(answer),
            "the next kept"
        );
        let known = memo.known.lock().expect("memo");
        assert_eq!(known.answers.len(), MAX_PAIRS);
        assert_eq!(known.order.len(), MAX_PAIRS);
    }
}
