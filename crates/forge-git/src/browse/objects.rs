//! The fast object read path of the browser (see [`super`] and
//! [`crate::batch`]): trees, blobs and commit headers read through the
//! repository's long-lived `cat-file --batch-command` process, and an
//! in-memory cache of what is immutable by object id.
//!
//! - **Same answers**: a tree object is parsed here (`<mode> <name>\0<id>`)
//!   with git's own rules — modes canonicalised like `tree-walk.c`
//!   (`canon_mode`), the type from the mode, entries in the tree's order,
//!   blob sizes from `info` (`None` for a tree, a submodule, or a blob git
//!   does not have, as `ls-tree --long` prints `-` / `BAD`) — so a listing
//!   is exactly what `ls-tree -z --long` gives.
//! - **Fallback**: every function here returns `None` when it cannot
//!   answer (no process, a failed exchange — logged once by
//!   [`Browser::batch_failed`] — a missing or oversized object, a tree it
//!   cannot parse, the deadline); the caller then runs the one-shot
//!   command, which gives the canonical answer or error.
//! - **Cache**: per `(repository, object id)` — trees parsed, listings
//!   with sizes, a commit's root tree, and history pages of a commit id
//!   (a page of `log <commit> -- <path>` never changes: replace refs are
//!   off, `%an` is not mailmapped). Bounded by
//!   [`super::BrowseLimits::object_cache_bytes`], least recently used
//!   first. Refs are never cached here.

use std::collections::{BTreeMap, HashMap};
use std::mem::size_of;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use forge_core::RepoId;

use super::path::RepoPath;
use super::tree::{log_skipped, EntryKind, ParsedTree, TreeEntry};
use super::{Browser, Deadline};
use crate::batch::{BatchError, Contents, Info};

/// A tree object larger than this is listed by `ls-tree` (it would be
/// read whole here).
const MAX_RAW_TREE_BYTES: u64 = 4 * 1024 * 1024;

/// A commit object larger than this is not read here (its header is all
/// that is needed; a real commit is far smaller).
const MAX_COMMIT_BYTES: u64 = 1024 * 1024;

/// A history page larger than this is not cached.
const MAX_CACHED_LOG_BYTES: usize = 1024 * 1024;

/// A whole-tree listing larger than this is not cached.
const MAX_CACHED_FULL_TREE_BYTES: usize = 1024 * 1024;

/// The most trees [`Browser::fast_full_tree`] reads for one listing (a
/// larger tree is listed by `ls-tree`; ADR-0037 Amendment 2026-11-30 j).
const MAX_WALK_TREES: usize = 128;

/// The most output [`Browser::fast_full_tree`] builds (what is kept of a
/// whole-tree listing at most; more is listed by `ls-tree`).
const MAX_WALKED_BYTES: usize = MAX_CACHED_FULL_TREE_BYTES;

/// How long a repository whose tree was too large to walk is listed by
/// `ls-tree` at once (no walk tried; review MEDIUM: a large repository
/// would otherwise read up to [`MAX_WALK_TREES`] trees on every listing).
const WALK_REFUSED_FOR: std::time::Duration = std::time::Duration::from_secs(600);

/// The most repositories [`WalkRefused`] remembers (past it, it starts
/// over: a walk is tried again once).
const MAX_WALK_REFUSED: usize = 1024;

/// The repositories whose tree was too large to walk, and since when.
#[derive(Debug, Default)]
pub(super) struct WalkRefused(Mutex<HashMap<RepoId, tokio::time::Instant>>);

impl WalkRefused {
    fn refused(&self, repo: RepoId) -> bool {
        let seen = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        seen.get(&repo)
            .is_some_and(|at| at.elapsed() < WALK_REFUSED_FOR)
    }

    fn refuse(&self, repo: RepoId) {
        let mut seen = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.len() >= MAX_WALK_REFUSED {
            seen.clear();
        }
        seen.insert(repo, tokio::time::Instant::now());
    }
}

/// The most blobs, and bytes, [`Browser::fast_blobs`] reads in one call
/// (more are read by one `cat-file --batch`).
const MAX_FAST_BLOBS: usize = 512;
const MAX_FAST_BLOB_BYTES: u64 = 1024 * 1024;

const HEX: &[u8; 16] = b"0123456789abcdef";

/// One entry of a tree object, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RawEntry {
    /// Canonical mode (see [`canon_mode`]).
    pub(super) mode: u32,
    pub(super) name: Vec<u8>,
    pub(super) oid: String,
}

impl RawEntry {
    fn kind(&self) -> EntryKind {
        match self.mode {
            0o040_000 => EntryKind::Tree,
            0o160_000 => EntryKind::Submodule,
            0o120_000 => EntryKind::Symlink,
            _ => EntryKind::Blob,
        }
    }
}

/// git's `canon_mode` (`cache.h`): what `ls-tree` prints for a stored mode.
pub(super) fn canon_mode(mode: u32) -> u32 {
    match mode & 0o170_000 {
        0o100_000 => {
            if mode & 0o100 != 0 {
                0o100_755
            } else {
                0o100_644
            }
        }
        0o120_000 => 0o120_000,
        0o040_000 => 0o040_000,
        _ => 0o160_000,
    }
}

/// A tree object's bytes → its entries (`None`: not a well-formed tree;
/// `ls-tree` decides then). `id_bytes`: 20 (SHA-1) or 32 (SHA-256).
pub(super) fn parse_raw_tree(data: &[u8], id_bytes: usize) -> Option<Vec<RawEntry>> {
    let mut entries = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest.iter().position(|b| *b == b' ')?;
        let mode_text = rest.get(..space)?;
        if mode_text.is_empty() || mode_text.len() > 7 {
            return None;
        }
        let mut mode: u32 = 0;
        for d in mode_text {
            if !(b'0'..=b'7').contains(d) {
                return None;
            }
            mode = mode * 8 + u32::from(d - b'0');
        }
        rest = rest.get(space + 1..)?;
        let nul = rest.iter().position(|b| *b == 0)?;
        let name = rest.get(..nul)?;
        if name.is_empty() {
            return None;
        }
        let id = rest.get(nul + 1..nul + 1 + id_bytes)?;
        let mut oid = String::with_capacity(id_bytes * 2);
        for b in id {
            oid.push(char::from(HEX[usize::from(b >> 4)]));
            oid.push(char::from(HEX[usize::from(b & 0xf)]));
        }
        entries.push(RawEntry {
            mode: canon_mode(mode),
            name: name.to_vec(),
            oid,
        });
        rest = rest.get(nul + 1 + id_bytes..)?;
    }
    entries.shrink_to_fit();
    Some(entries)
}

/// A tree listing as the API returns it (at most `max_tree_entries`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Listing {
    pub(super) entries: Vec<TreeEntry>,
    pub(super) truncated: bool,
    pub(super) not_utf8: usize,
}

// ── the cache ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    RawTree,
    Listing,
    RootTree,
    Log,
    /// `ls-tree -r -z --long --full-tree <commit>` as printed (the key is
    /// the commit id): a whole tree's files never change for one commit.
    FullTree,
}

type Key = (RepoId, Kind, String);

#[derive(Debug, Clone)]
enum Value {
    RawTree(Arc<Vec<RawEntry>>),
    Listing(Arc<Listing>),
    RootTree(Arc<str>),
    Log(Arc<(Vec<u8>, bool)>),
    /// A whole-tree `ls-tree -r` output and whether it was cut.
    FullTree(Arc<(Vec<u8>, bool)>),
}

/// An `Arc`'s two counters.
const ARC_HEADER: usize = 2 * size_of::<usize>();

impl Value {
    /// The memory the value holds: its allocations at their capacity.
    fn heap_bytes(&self) -> usize {
        match self {
            Self::RawTree(t) => {
                ARC_HEADER
                    + size_of::<Vec<RawEntry>>()
                    + t.capacity() * size_of::<RawEntry>()
                    + t.iter()
                        .map(|e| e.name.capacity() + e.oid.capacity())
                        .sum::<usize>()
            }
            Self::Listing(l) => {
                ARC_HEADER
                    + size_of::<Listing>()
                    + l.entries.capacity() * size_of::<TreeEntry>()
                    + l.entries
                        .iter()
                        .map(|e| e.name.capacity() + e.mode.capacity() + e.oid.capacity())
                        .sum::<usize>()
            }
            Self::RootTree(t) => ARC_HEADER + t.len(),
            Self::Log(l) | Self::FullTree(l) => {
                ARC_HEADER + size_of::<(Vec<u8>, bool)>() + l.0.capacity()
            }
        }
    }
}

/// What one entry costs besides its value: the key in both indexes (the
/// order index holds a copy), the slot, and the hash table's and the
/// B-tree's slack per entry.
fn entry_overhead(key: &Key) -> usize {
    2 * (size_of::<Key>() + key.2.capacity()) + size_of::<Slot>() + size_of::<u64>() + 48
}

#[derive(Debug)]
struct Slot {
    value: Value,
    bytes: usize,
    tick: u64,
}

#[derive(Debug, Default)]
struct CacheInner {
    map: HashMap<Key, Slot>,
    order: BTreeMap<u64, Key>,
    bytes: usize,
    tick: u64,
}

/// Every cache of this process, so a repository whose files are removed
/// or rewritten is forgotten wherever it is cached ([`forget_everywhere`]).
static CACHES: Mutex<Vec<Weak<ObjectCache>>> = Mutex::new(Vec::new());

/// What is immutable by object id, least recently used out first.
#[derive(Debug)]
pub(super) struct ObjectCache {
    cap: usize,
    inner: Mutex<CacheInner>,
}

impl ObjectCache {
    pub(super) fn new(cap: usize) -> Arc<Self> {
        let cache = Arc::new(Self {
            cap,
            inner: Mutex::new(CacheInner::default()),
        });
        let mut caches = CACHES.lock().unwrap_or_else(PoisonError::into_inner);
        caches.retain(|c| c.strong_count() > 0);
        caches.push(Arc::downgrade(&cache));
        cache
    }

    fn get(&self, key: &Key) -> Option<Value> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.tick += 1;
        let tick = inner.tick;
        let CacheInner { map, order, .. } = &mut *inner;
        let slot = map.get_mut(key)?;
        order.remove(&slot.tick);
        slot.tick = tick;
        order.insert(tick, key.clone()); // clone: the order index owns its key
        Some(slot.value.clone())
    }

    fn put(&self, key: Key, value: Value) {
        let bytes = value.heap_bytes() + entry_overhead(&key);
        if bytes > self.cap / 4 {
            return; // one entry never takes a large share
        }
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.tick += 1;
        let tick = inner.tick;
        if let Some(old) = inner.map.remove(&key) {
            inner.order.remove(&old.tick);
            inner.bytes -= old.bytes;
        }
        while inner.bytes + bytes > self.cap {
            let Some((_, oldest)) = inner.order.pop_first() else {
                break;
            };
            if let Some(old) = inner.map.remove(&oldest) {
                inner.bytes -= old.bytes;
            }
        }
        inner.order.insert(tick, key.clone()); // clone: both indexes own the key
        inner.map.insert(key, Slot { value, bytes, tick });
        inner.bytes += bytes;
    }

    /// Drop everything cached for `repo`.
    pub(super) fn forget(&self, repo: RepoId) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let CacheInner {
            map, order, bytes, ..
        } = &mut *inner;
        map.retain(|key, slot| {
            if key.0 != repo {
                return true;
            }
            order.remove(&slot.tick);
            *bytes -= slot.bytes;
            false
        });
    }

    /// Bytes held (tests).
    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bytes
    }

    /// Entries held for `repo` (tests).
    #[cfg(test)]
    pub(super) fn entries_of(&self, repo: RepoId) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map
            .keys()
            .filter(|k| k.0 == repo)
            .count()
    }
}

/// Drop `repo` from every object cache of this process.
pub(super) fn forget_everywhere(repo: RepoId) {
    let caches: Vec<Arc<ObjectCache>> = CACHES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(Weak::upgrade)
        .collect();
    for cache in caches {
        cache.forget(repo);
    }
}

// ── the fast reads ─────────────────────────────────────────────────────

impl Browser {
    /// A failed batch exchange, said once (warn, FG-GIT-0032); a busy
    /// pool is only a debug event (nothing failed).
    fn batch_failed(&self, repo: RepoId, op: &'static str, err: BatchError) {
        match err {
            BatchError::Busy => tracing::debug!(
                target: "forge_git::browse",
                repo_id = repo.get(),
                op,
                "forge.git.batch.busy"
            ),
            BatchError::Failed(e) => {
                let reason = e
                    .context()
                    .iter()
                    .find(|(k, _)| *k == "reason")
                    .map(|(_, v)| v.clone()) // clone: logged after the borrow
                    .unwrap_or_default();
                tracing::warn!(
                    target: "forge_git::browse",
                    error_code = e.code().id(),
                    error = %e,
                    reason,
                    op,
                    repo_id = repo.get(),
                    "forge.git.batch.fallback"
                );
            }
        }
    }

    pub(super) async fn batch_info(
        &self,
        repo: RepoId,
        dir: &Path,
        oids: &[&str],
        deadline: Deadline,
    ) -> Option<Vec<Info>> {
        let pool = self.batch.as_ref()?;
        let budget = deadline.left().ok()?.min(self.limits.batch_timeout);
        match pool.info(dir, oids, budget).await {
            Ok(v) if v.len() == oids.len() => Some(v),
            Ok(_) => None,
            Err(e) => {
                self.batch_failed(repo, "info", e);
                None
            }
        }
    }

    pub(super) async fn batch_contents(
        &self,
        repo: RepoId,
        dir: &Path,
        oid: &str,
        max: u64,
        deadline: Deadline,
    ) -> Option<Contents> {
        let pool = self.batch.as_ref()?;
        let budget = deadline.left().ok()?.min(self.limits.batch_timeout);
        match pool.contents(dir, oid, max, budget).await {
            Ok(c) => Some(c),
            Err(e) => {
                self.batch_failed(repo, "contents", e);
                None
            }
        }
    }

    /// The root tree of `commit` (a commit id; a tree id is its own).
    pub(super) async fn fast_root_tree(
        &self,
        repo: RepoId,
        dir: &Path,
        commit: &str,
        deadline: Deadline,
    ) -> Option<String> {
        let key: Key = (repo, Kind::RootTree, commit.to_owned());
        if let Some(Value::RootTree(t)) = self.objects.get(&key) {
            return Some(t.to_string());
        }
        let tree = match self
            .batch_contents(repo, dir, commit, MAX_COMMIT_BYTES, deadline)
            .await?
        {
            Contents::Found { kind, data } if kind == "commit" => {
                let first = data.split(|b| *b == b'\n').next()?;
                let hex = std::str::from_utf8(first.strip_prefix(b"tree ")?).ok()?;
                super::object_id(hex).filter(|t| t.len() == commit.len())?
            }
            Contents::Found { kind, .. } if kind == "tree" => commit.to_ascii_lowercase(),
            Contents::Found { .. } | Contents::Missing | Contents::TooLarge { .. } => return None,
        };
        self.objects
            .put(key, Value::RootTree(Arc::from(tree.as_str())));
        Some(tree)
    }

    /// The entries of the tree `tree` as stored.
    pub(super) async fn fast_raw_tree(
        &self,
        repo: RepoId,
        dir: &Path,
        tree: &str,
        deadline: Deadline,
    ) -> Option<Arc<Vec<RawEntry>>> {
        let key: Key = (repo, Kind::RawTree, tree.to_owned());
        if let Some(Value::RawTree(t)) = self.objects.get(&key) {
            return Some(t);
        }
        let Contents::Found { kind, data } = self
            .batch_contents(repo, dir, tree, MAX_RAW_TREE_BYTES, deadline)
            .await?
        else {
            return None;
        };
        if kind != "tree" {
            return None;
        }
        let entries = Arc::new(parse_raw_tree(&data, tree.len() / 2)?);
        self.objects.put(key, Value::RawTree(Arc::clone(&entries)));
        Some(entries)
    }

    /// The listing of the tree `tree` (at most `max_tree_entries`, with
    /// blob sizes).
    pub(super) async fn fast_listing(
        &self,
        repo: RepoId,
        dir: &Path,
        tree: &str,
        deadline: Deadline,
    ) -> Option<Arc<Listing>> {
        let key: Key = (repo, Kind::Listing, tree.to_owned());
        let cached = match self.objects.get(&key) {
            Some(Value::Listing(l)) => Some(l),
            Some(Value::RawTree(_) | Value::RootTree(_) | Value::Log(_) | Value::FullTree(_))
            | None => None,
        };
        let listing = match cached {
            Some(l) => l,
            None => {
                let raw = self.fast_raw_tree(repo, dir, tree, deadline).await?;
                let listing = Arc::new(self.listing_of(repo, dir, &raw, deadline).await?);
                self.objects.put(key, Value::Listing(Arc::clone(&listing)));
                listing
            }
        };
        // Said on every listing, like `ls-tree`'s parse.
        log_skipped(
            repo,
            &ParsedTree {
                not_utf8: listing.not_utf8,
                ..ParsedTree::default()
            },
        );
        Some(listing)
    }

    async fn listing_of(
        &self,
        repo: RepoId,
        dir: &Path,
        raw: &[RawEntry],
        deadline: Deadline,
    ) -> Option<Listing> {
        let max = self.limits.max_tree_entries;
        let mut listing = Listing {
            entries: Vec::new(),
            truncated: false,
            not_utf8: 0,
        };
        for e in raw {
            let Ok(name) = std::str::from_utf8(&e.name) else {
                listing.not_utf8 += 1;
                continue;
            };
            if listing.entries.len() >= max {
                listing.truncated = true;
                break;
            }
            listing.entries.push(TreeEntry {
                name: name.to_owned(),
                kind: e.kind(),
                mode: format!("{:06o}", e.mode),
                oid: e.oid.clone(), // clone: the cached raw tree keeps its own
                size: None,
            });
        }
        let blobs: Vec<usize> = listing
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.kind.is_blob())
            .map(|(i, _)| i)
            .collect();
        if !blobs.is_empty() {
            let oids: Vec<&str> = blobs
                .iter()
                .filter_map(|i| listing.entries.get(*i).map(|e| e.oid.as_str()))
                .collect();
            let infos = self.batch_info(repo, dir, &oids, deadline).await?;
            for (i, info) in blobs.iter().zip(infos) {
                if let (Some(entry), Info::Found { size, .. }) = (listing.entries.get_mut(*i), info)
                {
                    entry.size = Some(size);
                }
            }
        }
        Some(listing)
    }

    /// The entry at `path` (not the root) of `commit`, like `ls-tree
    /// --full-tree <commit> -- <path>`: `Some(None)` when there is none.
    pub(super) async fn fast_entry_at(
        &self,
        repo: RepoId,
        dir: &Path,
        commit: &str,
        path: &RepoPath,
        deadline: Deadline,
    ) -> Option<Option<TreeEntry>> {
        let mut tree = self.fast_root_tree(repo, dir, commit, deadline).await?;
        let segments: Vec<&str> = path.as_str().split('/').collect();
        let last = segments.len().checked_sub(1)?;
        for (i, segment) in segments.iter().enumerate() {
            let raw = self.fast_raw_tree(repo, dir, &tree, deadline).await?;
            let Some(found) = raw.iter().find(|e| e.name == segment.as_bytes()) else {
                return Some(None);
            };
            let kind = found.kind();
            if i < last {
                if kind != EntryKind::Tree {
                    return Some(None);
                }
                tree = found.oid.clone(); // clone: the next tree to read
                continue;
            }
            let size = if kind.is_blob() {
                match self
                    .batch_info(repo, dir, &[found.oid.as_str()], deadline)
                    .await?
                    .into_iter()
                    .next()?
                {
                    Info::Found { size, .. } => Some(size),
                    Info::Missing => None,
                }
            } else {
                None
            };
            return Some(Some(TreeEntry {
                name: (*segment).to_owned(),
                kind,
                mode: format!("{:06o}", found.mode),
                oid: found.oid.clone(), // clone: the cached raw tree keeps its own
                size,
            }));
        }
        None
    }

    /// The contents of `blobs` (full ids with their listed sizes) through
    /// the long-lived process, in order (ADR-0037 Amendment 2026-11-30 j).
    /// `None`: fall back (no process, a failed exchange — logged once —,
    /// one of them not a blob of its listed size, the deadline).
    pub(super) async fn fast_blobs(
        &self,
        repo: RepoId,
        dir: &Path,
        blobs: &[(&str, u64)],
        deadline: Deadline,
    ) -> Option<Vec<Vec<u8>>> {
        let pool = self.batch.as_ref()?;
        let total: u64 = blobs.iter().map(|(_, size)| *size).sum();
        if blobs.is_empty() || blobs.len() > MAX_FAST_BLOBS || total > MAX_FAST_BLOB_BYTES {
            return None;
        }
        let budget = deadline.left().ok()?.min(self.limits.batch_timeout);
        match pool.blobs(dir, blobs, budget).await {
            Ok(v) => v.filter(|v| v.len() == blobs.len()),
            Err(e) => {
                self.batch_failed(repo, "blobs", e);
                None
            }
        }
    }

    /// `ls-tree -r -z --long --full-tree <commit>` as git prints it, built
    /// from the tree objects read through the long-lived process
    /// (ADR-0037 Amendment 2026-11-30 j): the stored entries depth first in
    /// the trees' order (git's own walk), the canonical modes, the type
    /// from the mode, the blob sizes from one `info` (`%7s`), `-` for a
    /// submodule; trees themselves are not printed (no `-t`). `None`: fall
    /// back to `ls-tree` — no process, more than [`MAX_WALK_TREES`] trees
    /// or [`MAX_WALKED_BYTES`] of output (then the repository is not
    /// walked again for [`WALK_REFUSED_FOR`]), a tree it cannot parse, a blob
    /// `info` does not find as a blob (git would print `BAD`), the
    /// deadline.
    pub(super) async fn fast_full_tree(
        &self,
        repo: RepoId,
        dir: &Path,
        commit: &str,
        deadline: Deadline,
    ) -> Option<Vec<u8>> {
        self.batch.as_ref()?;
        if self.walk_refused.refused(repo) {
            return None;
        }
        let root = self.fast_root_tree(repo, dir, commit, deadline).await?;
        // (mode, path, id) of every printed entry, in git's order.
        let mut printed: Vec<(u32, Vec<u8>, String)> = Vec::new();
        let mut bytes = 0usize;
        let mut trees = 1usize;
        // Depth first: a tree's entries are printed where it stands.
        let mut stack: Vec<(Vec<u8>, Arc<Vec<RawEntry>>, usize)> = Vec::new();
        let raw = self.fast_raw_tree(repo, dir, &root, deadline).await?;
        stack.push((Vec::new(), raw, 0));
        while let Some(top) = stack.last_mut() {
            let Some(e) = top.1.get(top.2) else {
                stack.pop();
                continue;
            };
            let (mode, kind, oid) = (e.mode, e.kind(), e.oid.clone()); // clone: read after the borrow
            let mut path = top.0.clone(); // clone: each entry's own path
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(&e.name);
            top.2 += 1;
            if kind == EntryKind::Tree {
                trees += 1;
                if trees > MAX_WALK_TREES {
                    self.walk_refused.refuse(repo);
                    return None;
                }
                let sub = self.fast_raw_tree(repo, dir, &oid, deadline).await?;
                stack.push((path, sub, 0));
                continue;
            }
            // `<mode> <type> <id> <size>` TAB `<path>` NUL, the size padded to 7.
            bytes = bytes.saturating_add(path.len() + oid.len() + 24);
            if bytes > MAX_WALKED_BYTES {
                self.walk_refused.refuse(repo);
                return None;
            }
            printed.push((mode, path, oid));
        }
        let blobs: Vec<&str> = printed
            .iter()
            .filter(|(mode, _, _)| !matches!(*mode, 0o160_000))
            .map(|(_, _, oid)| oid.as_str())
            .collect();
        let mut sizes = if blobs.is_empty() {
            Vec::new()
        } else {
            self.batch_info(repo, dir, &blobs, deadline).await?
        }
        .into_iter();
        let mut out = Vec::with_capacity(bytes);
        for (mode, path, oid) in &printed {
            let (kind, size) = if *mode == 0o160_000 {
                ("commit", "-".to_owned())
            } else {
                match sizes.next()? {
                    Info::Found { kind, size } if kind == "blob" => ("blob", size.to_string()),
                    Info::Found { .. } | Info::Missing => return None,
                }
            };
            out.extend_from_slice(format!("{mode:06o} {kind} {oid} {size:>7}\t").as_bytes());
            out.extend_from_slice(path);
            out.push(0);
        }
        Some(out)
    }

    /// The root entry `name` (one path component) of `tree` (a tree or a
    /// commit id), read through the long-lived process only (ADR-0037
    /// Amendment 2026-11-30 j: the merge result's `.forge-ci.yml` probe).
    /// `Some(None)`: there is none. `None`: it cannot answer (no process,
    /// a failed exchange, the repository's slots busy, `timeout`) — the
    /// caller asks git (`ls-tree`).
    pub async fn root_entry_kept(
        &self,
        repo: RepoId,
        tree: &str,
        name: &str,
        timeout: std::time::Duration,
    ) -> Option<Option<TreeEntry>> {
        self.batch.as_ref()?;
        let path = RepoPath::parse(name).ok()?;
        if path.is_root() || path.as_str().contains('/') {
            return None;
        }
        let dir = self.storage.existing(repo).ok()?;
        let deadline = Deadline::new(timeout.min(self.limits.timeout));
        let _slot = self.claim(repo, deadline).await.ok()?;
        self.fast_entry_at(repo, &dir, tree, &path, deadline).await
    }

    /// The whole blob `oid` of `size` bytes (`None`: fall back).
    pub(super) async fn fast_blob(
        &self,
        repo: RepoId,
        dir: &Path,
        oid: &str,
        size: u64,
        deadline: Deadline,
    ) -> Option<Vec<u8>> {
        match self.batch_contents(repo, dir, oid, size, deadline).await? {
            Contents::Found { kind, data } if kind == "blob" && data.len() as u64 == size => {
                Some(data)
            }
            Contents::Found { .. } | Contents::Missing | Contents::TooLarge { .. } => None,
        }
    }

    /// `info` of one object (`None`: fall back).
    pub(super) async fn fast_info(
        &self,
        repo: RepoId,
        dir: &Path,
        oid: &str,
        deadline: Deadline,
    ) -> Option<Info> {
        self.batch_info(repo, dir, &[oid], deadline)
            .await?
            .into_iter()
            .next()
    }

    /// A cached history page (`log` stdout and whether it was cut).
    pub(super) fn cached_log(&self, repo: RepoId, key: &str) -> Option<Arc<(Vec<u8>, bool)>> {
        match self.objects.get(&(repo, Kind::Log, key.to_owned())) {
            Some(Value::Log(l)) => Some(l),
            Some(
                Value::RawTree(_) | Value::RootTree(_) | Value::Listing(_) | Value::FullTree(_),
            )
            | None => None,
        }
    }

    pub(super) fn store_log(&self, repo: RepoId, key: String, page: Arc<(Vec<u8>, bool)>) {
        if page.0.len() > MAX_CACHED_LOG_BYTES {
            return;
        }
        self.objects.put((repo, Kind::Log, key), Value::Log(page));
    }

    /// A cached whole-tree `ls-tree -r` of `commit` (its stdout and
    /// whether it was cut; ADR-0037 Amendment 2026-11-29 d).
    pub(super) fn cached_full_tree(
        &self,
        repo: RepoId,
        commit: &str,
    ) -> Option<Arc<(Vec<u8>, bool)>> {
        match self.objects.get(&(repo, Kind::FullTree, commit.to_owned())) {
            Some(Value::FullTree(l)) => Some(l),
            Some(Value::RawTree(_) | Value::RootTree(_) | Value::Listing(_) | Value::Log(_))
            | None => None,
        }
    }

    pub(super) fn store_full_tree(&self, repo: RepoId, commit: &str, out: Arc<(Vec<u8>, bool)>) {
        if out.0.len() > MAX_CACHED_FULL_TREE_BYTES {
            return;
        }
        self.objects.put(
            (repo, Kind::FullTree, commit.to_owned()),
            Value::FullTree(out),
        );
    }

    /// The object cache (tests).
    #[cfg(test)]
    pub(super) fn object_cache_bytes(&self) -> usize {
        self.objects.bytes()
    }
}
