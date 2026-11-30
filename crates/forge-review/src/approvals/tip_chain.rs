//! ADR-0037 Amendment 2026-11-30 k: the target tips one `forge serve`
//! saw, per (repository, target branch), in the order the branch moved
//! forward, each with the commits it added to the tip before it (git's
//! `rev-list --parents <tip> ^<previous>`, read once per new tip and
//! shared by every merge request on that branch).
//!
//! With `T0 … Tn` in the chain, `commits(Tk) = commits(T0) ∪ A1 ∪ … ∪ Ak`
//! (each link was checked to be a forward move: `Git::moved_since`). Two
//! questions are answered from it, both exact:
//!
//! - **a kept range on a later tip**: git gave `R = commits(head) −
//!   commits(Ti)`; for `Tk` (`i ≤ k`) the range is `R − (Ai+1 ∪ … ∪ Ak)`,
//!   which is `R` itself when none of `R` was added in between
//!   ([`TipChains::added_between`]);
//! - **a head of one commit on a seen tip**: a head whose only parent `P`
//!   is a tip of the chain at or before `Tk`, or a commit a link at or
//!   before `Tk` added (not the first link's), and which no link up to
//!   `Tk` added: then `P` is in `commits(Tk)`, the head is not (it is not
//!   in `commits(T0)` either, as `P` is not, or `P` is `T0`), so the range
//!   is the head alone ([`TipChains::single_commit_range`]).
//!
//! Bounded: [`MAX_CHAINS`] branches, [`MAX_LINKS`] tips each (the oldest
//! dropped first; the new first link then forgets what it added, which
//! only the first link's set may not be used for).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use forge_core::{ObjectId, RepoId};

/// The most branches a process keeps a chain for.
pub(crate) const MAX_CHAINS: usize = 16;
/// The most tips of one chain.
pub(crate) const MAX_LINKS: usize = 64;

/// (repository, target branch).
pub(crate) type ChainKey = (RepoId, String);

#[derive(Debug, Clone)]
struct Link {
    tip: ObjectId,
    /// What `tip` added to the tip before it (empty for the first link:
    /// unknown, and never used).
    added: Arc<HashSet<ObjectId>>,
}

#[derive(Debug, Default)]
pub(crate) struct TipChains {
    chains: HashMap<ChainKey, VecDeque<Link>>,
    order: VecDeque<ChainKey>,
    /// The last tip that was no forward move of its chain's last, per
    /// chain (a second refusal of the same tip restarts the chain).
    refused: HashMap<ChainKey, ObjectId>,
}

impl TipChains {
    fn chain(&self, key: &ChainKey) -> Option<&VecDeque<Link>> {
        self.chains.get(key)
    }

    fn position(&self, key: &ChainKey, tip: &ObjectId) -> Option<usize> {
        self.chain(key)?.iter().position(|l| &l.tip == tip)
    }

    /// Whether `tip` is in the chain of `key`.
    pub(crate) fn has(&self, key: &ChainKey, tip: &ObjectId) -> bool {
        self.position(key, tip).is_some()
    }

    /// The chain's newest tip.
    pub(crate) fn last(&self, key: &ChainKey) -> Option<ObjectId> {
        self.chain(key)?.back().map(|l| l.tip.clone()) // clone: the caller reads git with it
    }

    /// A chain of `tip` alone for `key` when it has none (another
    /// evaluation may have started it meanwhile: that one stays).
    pub(crate) fn start(&mut self, key: ChainKey, tip: ObjectId) {
        if !self.chains.contains_key(&key) {
            self.restart(key, tip);
        }
    }

    /// Whether `tip` was the last tip refused for `key` too (then it is
    /// forgotten); else it is remembered as refused once.
    pub(crate) fn refused_again(&mut self, key: &ChainKey, tip: &ObjectId) -> bool {
        if self.refused.get(key) == Some(tip) {
            self.refused.remove(key);
            return true;
        }
        if self.refused.len() >= MAX_CHAINS && !self.refused.contains_key(key) {
            self.refused.clear();
        }
        self.refused.insert(key.clone(), tip.clone()); // clone: kept for the next refusal
        false
    }

    /// A chain of `tip` alone for `key` (a first tip, or one that is no
    /// forward move of the last: a reset, or a move too long to keep).
    pub(crate) fn restart(&mut self, key: ChainKey, tip: ObjectId) {
        let first = Link {
            tip,
            added: Arc::default(),
        };
        if let Some(chain) = self.chains.get_mut(&key) {
            chain.clear();
            chain.push_back(first);
            return;
        }
        while self.order.len() >= MAX_CHAINS {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            self.chains.remove(&old);
        }
        self.order.push_back(key.clone()); // clone: the map keeps the other
        self.chains.insert(key, VecDeque::from([first]));
    }

    /// `tip` after `after` (still the chain's last), having added `added`;
    /// `false` when the chain moved on meanwhile (nothing changes).
    pub(crate) fn append(
        &mut self,
        key: &ChainKey,
        after: &ObjectId,
        tip: ObjectId,
        added: HashSet<ObjectId>,
    ) -> bool {
        let Some(chain) = self.chains.get_mut(key) else {
            return false;
        };
        if chain.back().map(|l| &l.tip) != Some(after) {
            return false;
        }
        chain.push_back(Link {
            tip,
            added: Arc::new(added),
        });
        while chain.len() > MAX_LINKS {
            chain.pop_front();
            if let Some(first) = chain.front_mut() {
                first.added = Arc::default();
            }
        }
        true
    }

    /// Whether a link after `from` up to `tip` added one of `commits`;
    /// `None` when `from` and `tip` are not both in the chain, `from` at
    /// or before `tip`.
    pub(crate) fn added_between(
        &self,
        key: &ChainKey,
        (from, tip): (&ObjectId, &ObjectId),
        commits: &[ObjectId],
    ) -> Option<bool> {
        let (i, k) = (self.position(key, from)?, self.position(key, tip)?);
        if i > k {
            return None;
        }
        let chain = self.chain(key)?;
        Some(
            chain
                .iter()
                .skip(i + 1)
                .take(k - i)
                .any(|l| commits.iter().any(|c| l.added.contains(c))),
        )
    }

    /// Whether the range of `head` (whose only parent is `parent`) on
    /// `tip` is `head` alone (module docs).
    pub(crate) fn single_commit_range(
        &self,
        key: &ChainKey,
        (head, parent): (&ObjectId, &ObjectId),
        tip: &ObjectId,
    ) -> bool {
        let (Some(chain), Some(k)) = (self.chain(key), self.position(key, tip)) else {
            return false;
        };
        let upto = || chain.iter().take(k + 1);
        let parent_in = upto()
            .enumerate()
            .any(|(j, l)| &l.tip == parent || (j > 0 && l.added.contains(parent)));
        let head_added = upto().skip(1).any(|l| l.added.contains(head));
        parent_in && !head_added && upto().all(|l| &l.tip != head)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> ObjectId {
        ObjectId::parse(&format!("{n:02x}").repeat(20)).expect("oid")
    }

    fn key() -> ChainKey {
        (RepoId::new(1), "refs/heads/main".to_owned())
    }

    fn set(ids: &[u8]) -> HashSet<ObjectId> {
        ids.iter().map(|n| id(*n)).collect()
    }

    /// T0 = 10; T1 = 11 added {11, 21} (a merge of head 21); T2 = 12
    /// added {12}.
    fn chain() -> TipChains {
        let mut c = TipChains::default();
        c.restart(key(), id(10));
        assert!(c.append(&key(), &id(10), id(11), set(&[11, 21])));
        assert!(c.append(&key(), &id(11), id(12), set(&[12])));
        c
    }

    #[test]
    fn a_kept_range_is_carried_only_over_links_that_added_none_of_it() {
        let mut c = chain();
        assert_eq!(
            c.added_between(&key(), (&id(10), &id(12)), &[id(30)]),
            Some(false)
        );
        assert_eq!(
            c.added_between(&key(), (&id(10), &id(12)), &[id(21)]),
            Some(true),
            "landed with T1"
        );
        assert_eq!(
            c.added_between(&key(), (&id(11), &id(12)), &[id(21)]),
            Some(false),
            "added before the range's tip"
        );
        assert_eq!(c.added_between(&key(), (&id(12), &id(10)), &[]), None);
        assert_eq!(c.added_between(&key(), (&id(9), &id(12)), &[]), None);
        assert!(!c.append(&key(), &id(11), id(13), set(&[13])), "moved on");
    }

    #[test]
    fn a_single_commit_head_on_a_seen_parent_is_its_own_range() {
        let c = chain();
        // Parent T0, T1, or a commit T1 added; the tip at or after it.
        assert!(c.single_commit_range(&key(), (&id(40), &id(10)), &id(12)));
        assert!(c.single_commit_range(&key(), (&id(40), &id(11)), &id(11)));
        assert!(c.single_commit_range(&key(), (&id(40), &id(21)), &id(12)));
        // Not yet on the tip, unknown parent, the head landed, the head a tip.
        assert!(!c.single_commit_range(&key(), (&id(40), &id(12)), &id(11)));
        assert!(!c.single_commit_range(&key(), (&id(40), &id(9)), &id(12)));
        assert!(!c.single_commit_range(&key(), (&id(21), &id(10)), &id(12)));
        assert!(!c.single_commit_range(&key(), (&id(11), &id(10)), &id(12)));
        assert!(!c.single_commit_range(&key(), (&id(40), &id(10)), &id(99)));
    }

    #[test]
    fn the_chains_are_bounded_and_a_dropped_first_link_forgets_what_it_added() {
        let mut c = chain();
        for n in 13..13 + u8::try_from(MAX_LINKS).expect("small") {
            assert!(c.append(&key(), &id(n - 1), id(n), set(&[n])));
        }
        assert_eq!(c.chain(&key()).map(VecDeque::len), Some(MAX_LINKS));
        assert!(!c.has(&key(), &id(10)));
        let first = c
            .chain(&key())
            .and_then(|ch| ch.front().cloned())
            .expect("first");
        assert!(first.added.is_empty());
        // Its tip still seeds; what it added does not.
        let at = c.last(&key()).expect("last");
        assert!(c.single_commit_range(&key(), (&id(200), &first.tip), &at));
        for n in 0..=u8::try_from(MAX_CHAINS).expect("small") {
            c.restart((RepoId::new(100 + i64::from(n)), "x".to_owned()), id(n));
        }
        assert_eq!(c.chains.len(), MAX_CHAINS);
        c.restart(key(), id(1));
        assert_eq!(c.last(&key()), Some(id(1)));
        c.start(key(), id(2));
        assert_eq!(c.last(&key()), Some(id(1)), "a started chain stays");
    }

    #[test]
    fn only_a_tip_refused_twice_in_a_row_restarts() {
        let mut c = chain();
        assert!(!c.refused_again(&key(), &id(50)));
        assert!(!c.refused_again(&key(), &id(51)), "another tip");
        assert!(c.refused_again(&key(), &id(51)));
        assert!(!c.refused_again(&key(), &id(51)), "forgotten after");
    }
}
