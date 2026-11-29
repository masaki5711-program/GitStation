#![allow(clippy::expect_used, clippy::unwrap_used)] // tests may fail loudly

use super::*;

/// The default bounds keep one scan's events under a change's cap (two per
/// tried pair) and its git time under the job's limit.
#[test]
fn the_default_bounds_fit_the_job() {
    let l = ScanLimits::default();
    assert!(l.pairs_max * 2 <= forge_db::change::MAX_EVENTS);
    assert!(l.pairs_max <= l.peers_max);
    assert!(l.budget + Duration::from_secs(30) <= forge_db::review::CONFLICT_SCAN_TIMEOUT);
    assert!(l.merge_tree.timeout <= l.budget);
}

fn set(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|p| (*p).to_owned()).collect()
}

/// Review HIGH: a path and a directory of it overlap (directory/file), so
/// the narrowing never drops such a pair; unrelated paths do not.
#[test]
fn a_path_and_its_directory_overlap() {
    assert!(overlaps(&set(&["d"]), &set(&["d/x"])));
    assert!(overlaps(&set(&["d/x/y"]), &set(&["d"])));
    assert!(overlaps(&set(&["a.txt"]), &set(&["a.txt"])));
    assert!(!overlaps(&set(&["d"]), &set(&["dx", "d.txt", "e/d"])));
}

/// Review HIGH: a conflict is downgraded only when every path is changed by
/// exactly one side AND by the target between the bases; a rename
/// destination (one side only, the target never touched it), an unknown
/// side or delta, an empty or cut list stay conflicts.
#[test]
fn only_a_target_only_conflict_is_downgraded() {
    let mine = set(&["a.txt", "b.txt"]);
    let theirs = set(&["b.txt"]);
    let delta = set(&["a.txt"]);
    let files = || vec!["a.txt".to_owned()];
    assert_eq!(
        verdict(files(), false, Some(&mine), Some(&theirs), Some(&delta)),
        Verdict::TargetOnly
    );
    // A rename destination only one side has, untouched by the target.
    let renamed = set(&["a.txt", "moved.txt"]);
    assert_eq!(
        verdict(
            vec!["moved.txt".to_owned()],
            false,
            Some(&renamed),
            Some(&set(&["a.txt"])),
            Some(&set(&[]))
        ),
        Verdict::Conflict {
            kept: vec!["moved.txt".to_owned()]
        }
    );
    for (truncated, m, d) in [
        (true, Some(&mine), Some(&delta)),
        (false, None, Some(&delta)),
        (false, Some(&mine), None),
    ] {
        assert!(
            matches!(
                verdict(files(), truncated, m, Some(&theirs), d),
                Verdict::Conflict { .. }
            ),
            "{truncated} {m:?} {d:?}"
        );
    }
    assert!(matches!(
        verdict(Vec::new(), false, Some(&mine), Some(&theirs), Some(&delta)),
        Verdict::Conflict { .. }
    ));
    // A mixed list keeps the paths that are not the target's.
    assert_eq!(
        verdict(
            vec!["a.txt".to_owned(), "b.txt".to_owned()],
            false,
            Some(&mine),
            Some(&theirs),
            Some(&delta)
        ),
        Verdict::Conflict {
            kept: vec!["b.txt".to_owned()]
        }
    );
}

/// Re-review MEDIUM: a directory renamed on one side (its old paths
/// deleted) and a path added under the old directory on the other are a
/// candidate; a deletion elsewhere is not.
#[test]
fn a_deleted_directory_shared_with_the_other_side_is_a_candidate() {
    let mine = Some(set(&["d/x", "d/y", "e/x", "e/y"]));
    let mine_deleted = Some(set(&["d/x", "d/y"]));
    let theirs = Some(set(&["d/new"]));
    let theirs_deleted = Some(set(&[]));
    assert!(is_candidate(
        (&mine, &mine_deleted),
        (&theirs, &theirs_deleted)
    ));
    assert!(is_candidate(
        (&theirs, &theirs_deleted),
        (&mine, &mine_deleted)
    ));
    let elsewhere = Some(set(&["f/new"]));
    assert!(!is_candidate(
        (&mine, &mine_deleted),
        (&elsewhere, &theirs_deleted)
    ));
    // A deleted top-level file has no directory to share.
    let top = Some(set(&["a.txt"]));
    assert!(!is_candidate((&top, &top), (&elsewhere, &theirs_deleted)));
    // Unknown sets are always candidates.
    assert!(is_candidate((&None, &None), (&theirs, &theirs_deleted)));
}

/// ADR-0037 Amendment h: the side cache keeps at most its bound, drops
/// the oldest read first and never replaces a kept read.
#[test]
fn the_side_cache_is_bounded_oldest_first() {
    let oid = |n: usize| ObjectId::parse(&format!("{n:040x}")).expect("oid");
    let repo = RepoId::new(1);
    let key = |n: usize| (repo, oid(0), oid(n));
    let read = |n: usize| (oid(n), Some(set(&["a"])), Some(set(&[])));
    let mut cache = SideCache::default();
    for n in 1..=SIDE_CACHE_ENTRIES {
        cache.put(key(n), read(n));
    }
    cache.put(key(1), read(99));
    assert_eq!(
        cache.get(&key(1)).map(|r| r.0),
        Some(oid(1)),
        "kept as read"
    );
    cache.put(key(SIDE_CACHE_ENTRIES + 1), read(SIDE_CACHE_ENTRIES + 1));
    assert_eq!(cache.reads.len(), SIDE_CACHE_ENTRIES);
    assert!(cache.get(&key(1)).is_none(), "the oldest went first");
    assert!(cache.get(&key(2)).is_some());
    assert!(cache.get(&key(SIDE_CACHE_ENTRIES + 1)).is_some());
    // Another repository or another tip is another read.
    assert!(cache.get(&(RepoId::new(2), oid(0), oid(2))).is_none());
    assert!(cache.get(&(repo, oid(7), oid(2))).is_none());
}
