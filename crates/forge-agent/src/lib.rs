//! forge agent parts (plan 16 A1, ADR-0032), pure: reads bytes, returns
//! values. No file, network, clock, DB or async runtime — the caller
//! (`gstn agent verify`, later forge-marketplace) reads the files.
//!
//! - [`parse_part`]: a part directory (`part.toml` and its files) → a
//!   [`Part`], with the lint: install paths only under `.claude/` (or
//!   `CLAUDE.md` / `.mcp.json`), regular files only, declared files only,
//!   at most [`MAX_PART_FILES`] files and [`MAX_PART_BYTES`] bytes.
//! - [`digest`]: the part's digest over a canonical encoding (sorted,
//!   length-prefixed), independent of the order files were listed or read.
//! - [`verify_signature`] / [`sign_digest`]: Ed25519 over the digest with a
//!   domain prefix; keys by `kid` from a [`KeyRing`].
//! - [`scan`]: the static scan — undeclared child processes / network /
//!   permission widening, code the scan cannot see through (computed
//!   `require`, `eval`, …), and MCP endpoints outside the allow-list.
//! - [`verify_lock`]: `.gitstation/agent.lock.json` against the working
//!   tree's managed files and the keys.
//! - [`import`]: seeding the marketplace (A6) — W1 `part.json` parts and
//!   Claude Code trees as `part.toml` parts, the two adapter parts.
//! - [`hook_test`] (A5b): the server-decided hook test job of a part — its
//!   fixed `.forge-ci.yml` bytes for a digest-pinned image, built the same
//!   way by the server and the runner.
//! - [`compile`] (A7): signed part versions → the managed files and the
//!   lock, deterministic; [`recommend`]: the rules-only recommendation
//!   (the base model and what it requires, the current lock's parts).
//!
//! - `tier` (plan 16 §10): official / community, part of the signed
//!   statement ([`sign_part`], [`verify_part_signature`]), and the
//!   community tier's limits ([`check_tier`]); `base`: base parts and
//!   [`compile_from_base`]; [`export_listing`]: what a download holds.
//! - `zip` (plan 16 §11.3 P2): the deterministic export ZIP
//!   ([`export_zip`]) and its strict reader ([`read_export_zip`]);
//!   `install`: what `gstn agent install` may write ([`plan_install`],
//!   `FG-AGENT-0022`).
//!
//! Every finding is a [`Problem`]: a registered `FG-AGENT-*` code, a stable
//! `reason` and an optional subject (a path, a host, a kid).

mod base;
pub mod bundle;
mod community;
mod compile;
mod destructive;
mod digest;
mod export;
pub mod hook_test;
pub mod import;
mod install;
mod kind;
mod lock;
mod manifest;
mod merge;
mod path;
mod recommend;
mod scan;
mod semver;
mod sign;
mod slug;
mod tier;
mod zip;

pub use base::{
    compile_from_base, resolve_base, BaseBuild, BaseSource, BaseSpec, Slot, SlotDecl,
    MAX_BASE_PARTS, MAX_BASE_SLOTS,
};
pub use community::{plain_text_char, MODELS};
pub use compile::{
    compile, is_merged_path, merge_json, CompileInput, Compiled, CustomFile, SourcePart,
    MAX_MERGE_SOURCE, MAX_SELECTED_PARTS, MERGED_PATHS, NO_PROJECT,
};
pub use digest::{digest, Digest};
pub use export::{export_listing, ExportEntry};
pub use install::{plan_install, InstallPlan};
pub use kind::{Capability, Kind};
pub use lock::{verify_lock, Lock, LockFile, LockPart, LockReport, LOCK_PATH};
pub use manifest::{
    parse_part, EntryKind, Manifest, Part, PartFile, TreeEntry, MANIFEST, MAX_PART_BYTES,
    MAX_PART_FILES,
};
pub use path::{case_key, check_install_path, is_managed_path, is_per_checkout_path};
pub use recommend::{recommend, CatalogVersion, Recommendation, Recommended, DEFAULT_ADAPTER};
pub use scan::{scan, ScanPolicy};
pub use semver::{split_require, Range, Version};
pub use sign::{
    public_key_from_seed, sign_digest, sign_digest_in, verify_signature, verify_signature_in,
    KeyRing, PublicKey, SignatureDomain, SIGNATURE_DOMAIN,
};
pub use slug::{is_namespaced_slug, MAX_SLUG};
pub use tier::{check_tier, check_tier_content, sign_part, verify_part_signature, Tier};
pub use zip::{crc32, export_zip, read_export_zip, write_zip, MAX_EXPORT_BYTES, MAX_EXPORT_FILES};

use forge_errors::ErrorCode;

/// One finding: what is wrong, why (a stable snake_case reason), and about
/// what (a path, a host, a kid — never file content).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub code: ErrorCode,
    pub reason: &'static str,
    pub subject: Option<String>,
}

impl Problem {
    pub(crate) fn new(code: ErrorCode, reason: &'static str, subject: Option<String>) -> Self {
        Self {
            code,
            reason,
            subject,
        }
    }

    pub(crate) fn about(code: ErrorCode, reason: &'static str, subject: &str) -> Self {
        Self::new(code, reason, Some(subject.to_owned()))
    }

    /// How serious the finding is when several are reported together: the
    /// first code of the most serious problem is the one a caller exits
    /// with (tampering before keys before drift before form).
    pub fn rank(&self) -> usize {
        const ORDER: [ErrorCode; 8] = [
            ErrorCode::PartSignatureInvalid,
            ErrorCode::SigningKeyUnavailable,
            ErrorCode::PartCapabilityUndeclared,
            ErrorCode::McpEndpointNotAllowed,
            ErrorCode::CommunityCapabilityNotAllowed,
            ErrorCode::AgentLockMismatch,
            ErrorCode::SelectionUnresolved,
            ErrorCode::PartManifestInvalid,
        ];
        ORDER
            .iter()
            .position(|c| *c == self.code)
            .unwrap_or(ORDER.len())
    }
}

/// The most serious of `problems` (module docs of [`Problem::rank`]).
pub fn worst(problems: &[Problem]) -> Option<&Problem> {
    problems.iter().min_by_key(|p| p.rank())
}

/// Lower-case hex of `bytes`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(DIGITS[usize::from(b >> 4)]));
        s.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    s
}

/// 32 bytes from 64 lower-case hex digits; anything else is `None`.
pub(crate) fn unhex32(s: &str) -> Option<[u8; 32]> {
    let bytes = s.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = nibble(*bytes.get(2 * i)?)?;
        let lo = nibble(*bytes.get(2 * i + 1)?)?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

/// SHA-256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    Sha256::digest(bytes).into()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "compile_tests.rs"]
mod compile_tests;

#[cfg(test)]
#[path = "base_tests.rs"]
mod base_tests;

#[cfg(test)]
#[path = "tier_tests.rs"]
mod tier_tests;

#[cfg(test)]
#[path = "tier_lock_tests.rs"]
mod tier_lock_tests;

#[cfg(test)]
#[path = "community_tests.rs"]
mod community_tests;

#[cfg(test)]
#[path = "destructive_tests.rs"]
mod destructive_tests;

#[cfg(test)]
#[path = "zip_tests.rs"]
mod zip_tests;

#[cfg(test)]
#[path = "official_bases_tests.rs"]
mod official_bases_tests;
