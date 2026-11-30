//! The raw tree diffs a [`crate::Git`] handle (and its clones) already
//! asked git for (ADR-0037 Amendment 2026-11-30 j): a document merge
//! request's prepare reads `diff-tree --no-renames -r -z --raw <base>
//! <head>` (the mergeability check's changed-path set), and the conflict
//! scan right after it asks the same diff twice more as names
//! (`--name-only`, and `--diff-filter=D`); a mergeability check again after
//! a landing reads it once more.
//!
//! Two object ids name their content (a commit's id covers its tree, a
//! tree's id every entry), so the diff of `base` and `head` in one
//! repository never changes: a complete output is kept and never goes
//! stale (`GIT_NO_REPLACE_OBJECTS=1`, forge's pinned config, and the one
//! `--no-renames -r -z --raw` form only). Only complete outputs are kept (a
//! failure, a timeout, a cut output is asked again), each at most
//! [`MAX_KEPT_BYTES`]; past [`MAX_DIFFS`] the oldest is dropped first. A
//! caller whose output cap is below a kept output's length gets "cut", as
//! git's own output would be at that cap. Two callers that miss the same
//! pair at once both ask git (the same answer). A repository restored or
//! re-created in place may lack an object the memo still answers for: the
//! caller's next git read of it fails with its code; a worker restart
//! forgets the memo.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use forge_core::ObjectId;

/// The most diffs kept.
pub(crate) const MAX_DIFFS: usize = 1024;

/// The longest output kept (16 KiB: about a hundred changed paths; a
/// larger diff is asked of git each time). At most 16 MiB in all.
pub(crate) const MAX_KEPT_BYTES: usize = 16 * 1024;

type Key = (PathBuf, ObjectId, ObjectId);

#[derive(Debug, Default)]
pub(crate) struct DiffMemo {
    known: Mutex<Known>,
}

/// The outputs, and their keys oldest first (the order they are dropped).
#[derive(Debug, Default)]
struct Known {
    outputs: HashMap<Key, Arc<[u8]>>,
    order: VecDeque<Key>,
}

impl DiffMemo {
    /// The complete `--raw` output of `base` → `head` in `repo`, if kept.
    pub(crate) fn get(&self, repo: &Path, base: &ObjectId, head: &ObjectId) -> Option<Arc<[u8]>> {
        let known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        // clone: the key owns its parts (a lookup builds one)
        let key = (repo.to_path_buf(), base.clone(), head.clone());
        let hit = known.outputs.get(&key).map(Arc::clone);
        if hit.is_some() {
            tracing::debug!(
                target: "forge_git",
                event = "forge.git.diff_remembered",
                base = base.as_str(),
                head = head.as_str(),
                "tree diff answered from an earlier git call (no process started)"
            );
        }
        hit
    }

    /// Whether the complete output of `base` → `head` in `repo` is kept
    /// (no event: nothing is answered from it here).
    pub(crate) fn has(&self, repo: &Path, base: &ObjectId, head: &ObjectId) -> bool {
        let known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        // clone: the key owns its parts (a lookup builds one)
        known
            .outputs
            .contains_key(&(repo.to_path_buf(), base.clone(), head.clone()))
    }

    /// Keep git's complete output for `base` → `head` in `repo`.
    pub(crate) fn put(&self, repo: &Path, base: &ObjectId, head: &ObjectId, output: &[u8]) {
        if output.len() > MAX_KEPT_BYTES {
            return;
        }
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        // clone: the memo owns its key
        let key = (repo.to_path_buf(), base.clone(), head.clone());
        if known.outputs.contains_key(&key) {
            return;
        }
        while known.outputs.len() >= MAX_DIFFS {
            let Some(oldest) = known.order.pop_front() else {
                break;
            };
            known.outputs.remove(&oldest);
        }
        known.order.push_back(key.clone()); // clone: the order and the map both hold it
        known.outputs.insert(key, Arc::from(output));
    }
}

/// The `--name-only -z` output (`<path>` NUL each) of a complete
/// `--no-renames --raw -z` output (`:<meta>` NUL `<path>` NUL each; without
/// renames every record names one path); with `deleted`, only the records
/// whose status is `D` (`--diff-filter=D`). `None`: not a raw output of
/// that form (the caller asks git).
pub(crate) fn names_of(raw: &[u8], deleted: bool) -> Option<Vec<u8>> {
    if raw.is_empty() {
        return Some(Vec::new());
    }
    let body = raw.strip_suffix(b"\0")?;
    let mut fields = body.split(|b| *b == 0);
    let mut out = Vec::with_capacity(raw.len() / 2);
    while let Some(meta) = fields.next() {
        let path = fields.next()?;
        if meta.first() != Some(&b':') || path.is_empty() {
            return None;
        }
        let status = meta.rsplit(|b| *b == b' ').next()?;
        if status.is_empty() {
            return None;
        }
        if deleted && status.first() != Some(&b'D') {
            continue;
        }
        out.extend_from_slice(path);
        out.push(0);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)] // tests may fail loudly

    use super::*;

    fn oid(c: char) -> ObjectId {
        ObjectId::parse(&c.to_string().repeat(40)).expect("oid")
    }

    #[test]
    fn names_are_the_raw_records_paths_and_the_deleted_ones() {
        let raw: &[u8] = b":100644 100644 aaaa bbbb M\0a.md\0:100644 000000 cccc 0000 D\0b/c.md\0:000000 100644 0000 dddd A\0d\0";
        assert_eq!(
            names_of(raw, false).expect("raw"),
            b"a.md\0b/c.md\0d\0".to_vec()
        );
        assert_eq!(names_of(raw, true).expect("raw"), b"b/c.md\0".to_vec());
        assert_eq!(names_of(b"", false).expect("empty"), Vec::<u8>::new());
        assert!(
            names_of(b":100644 100644 a b M\0a.md", false).is_none(),
            "cut"
        );
        assert!(names_of(b"a.md\0", false).is_none(), "not raw");
    }

    #[test]
    fn the_memo_keeps_complete_small_outputs_and_drops_the_oldest_past_its_bound() {
        let memo = DiffMemo::default();
        let repo = Path::new("r");
        memo.put(repo, &oid('a'), &oid('b'), b"x\0");
        assert_eq!(
            memo.get(repo, &oid('a'), &oid('b')).as_deref(),
            Some(&b"x\0"[..])
        );
        assert!(
            memo.get(repo, &oid('b'), &oid('a')).is_none(),
            "the order is the question"
        );
        assert!(memo.get(Path::new("other"), &oid('a'), &oid('b')).is_none());
        memo.put(repo, &oid('c'), &oid('d'), &vec![b'x'; MAX_KEPT_BYTES + 1]);
        assert!(
            memo.get(repo, &oid('c'), &oid('d')).is_none(),
            "too long to keep"
        );
        for i in 0..MAX_DIFFS {
            let head = ObjectId::parse(&format!("{i:040x}")).expect("oid");
            memo.put(repo, &oid('e'), &head, b"y\0");
        }
        assert!(
            memo.get(repo, &oid('a'), &oid('b')).is_none(),
            "the oldest is dropped"
        );
        let last = ObjectId::parse(&format!("{:040x}", MAX_DIFFS - 1)).expect("oid");
        assert!(memo.get(repo, &oid('e'), &last).is_some());
    }
}
