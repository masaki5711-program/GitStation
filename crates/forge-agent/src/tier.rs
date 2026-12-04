//! Publish tiers (plan 16 §10.1, ADR-0032 Amendment 2026-12-04).
//!
//! - **official**: published through the two-person review (A4/A5).
//! - **community**: published by the part's owner alone, unreviewed. Only
//!   text and references: kinds skill / agent / rule / command / base,
//!   Markdown files only (no script, JSON, `settings.json` or `.mcp.json`),
//!   no capability at all (`fs-write` included), no Markdown that runs
//!   anything (front matter `hooks:` / `command:` / `mcpServers:` and the
//!   other [`EXEC_KEYS`], a `` !` `` line), and no static-scan finding
//!   (`FG-AGENT-0018`). Its slug is namespaced (`@user/name`); an official
//!   slug never is.
//!
//! The tier is part of the signed statement, so it cannot be changed after
//! publication: the v2 statement is `"forge-agent-part-signature-v2\0"`
//! ‖ `"tier=<tier>\0"` ‖ the 32 digest bytes. A v1 statement (every part
//! signed before B1: [`crate::SIGNATURE_DOMAIN`] ‖ digest) carries no tier
//! and verifies as official only.

use forge_errors::ErrorCode;

use crate::sign::{sign_digest_in, verify_signature_in, SignatureDomain};
use crate::{
    is_namespaced_slug, scan, sha256, Digest, KeyRing, Kind, Manifest, Part, PartFile, Problem,
    ScanPolicy, SIGNATURE_DOMAIN,
};

const OFFICIAL_V2: SignatureDomain =
    SignatureDomain::new(b"forge-agent-part-signature-v2\0tier=official\0");
const COMMUNITY_V2: SignatureDomain =
    SignatureDomain::new(b"forge-agent-part-signature-v2\0tier=community\0");
const V1: SignatureDomain = SignatureDomain::new(SIGNATURE_DOMAIN);
const _: () = assert!(OFFICIAL_V2.is_well_formed() && COMMUNITY_V2.is_well_formed());

/// Who vouches for a part version (module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Tier {
    /// Two-person reviewed. A lock entry or row without a tier is this.
    #[default]
    Official,
    /// Published by its owner alone, unreviewed.
    Community,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Official => "official",
            Tier::Community => "community",
        }
    }

    pub fn parse(s: &str) -> Option<Tier> {
        match s {
            "official" => Some(Tier::Official),
            "community" => Some(Tier::Community),
            _ => None,
        }
    }

    fn domain(self) -> SignatureDomain {
        match self {
            Tier::Official => OFFICIAL_V2,
            Tier::Community => COMMUNITY_V2,
        }
    }
}

/// Sign a part `digest` with its `tier` (the v2 statement); base64 of the
/// 64-byte signature. For forge-marketplace's publish step and tests.
// The signed kind's own wrapper of the domain signer (clippy.toml).
#[allow(clippy::disallowed_methods)]
pub fn sign_part(seed: &[u8; 32], digest: &Digest, tier: Tier) -> Result<String, Problem> {
    sign_digest_in(tier.domain(), seed, digest)
}

/// Verify a part's `signature` of `digest` for the `tier` it is presented
/// with: the v2 statement of that tier, or — for official only — the v1
/// statement. A signature made for one tier never verifies for the other.
pub fn verify_part_signature(
    keys: &KeyRing,
    kid: &str,
    digest: &Digest,
    tier: Tier,
    signature: &str,
) -> Result<(), Problem> {
    let v2 = verify_signature_in(tier.domain(), keys, kid, digest, signature);
    match (tier, v2) {
        (_, Ok(())) => Ok(()),
        (Tier::Official, Err(p)) if p.reason == "bad_signature" => {
            verify_signature_in(V1, keys, kid, digest, signature)
        }
        (Tier::Official | Tier::Community, Err(p)) => Err(p),
    }
}

fn community(reason: &'static str, subject: &str) -> Problem {
    Problem::about(ErrorCode::CommunityCapabilityNotAllowed, reason, subject)
}

/// Whether `path` is a file a community part may not install: anything
/// but Markdown, and anything where a hook or a server lives.
fn not_text_path(path: &str) -> bool {
    let key = crate::case_key(path);
    !key.ends_with(".md")
        || key.starts_with(".claude/hooks/")
        || key == ".claude/settings.json"
        || key == ".mcp.json"
}

/// Front matter keys (compared ignoring case, `-` and `_`) through which
/// Markdown makes Claude Code run a program or reach a server.
pub const EXEC_KEYS: [&str; 7] = [
    "hooks",
    "command",
    "mcpservers",
    "statusline",
    "apikeyhelper",
    "env",
    "args",
];

/// Whether Markdown `text` may run anything: an executable front matter
/// key at any depth, or what the static scan already counts.
fn markdown_runs_code(text: &str) -> bool {
    if crate::scan::markdown_runs_commands(text) {
        return true;
    }
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return false;
    }
    lines
        .take_while(|l| l.trim_end() != "---")
        .filter_map(|l| l.trim().trim_start_matches("- ").split_once(':'))
        .any(|(key, _)| {
            let key: String = key
                .trim()
                .trim_matches(['"', '\''])
                .chars()
                .filter(|c| *c != '-' && *c != '_')
                .flat_map(char::to_lowercase)
                .collect();
            EXEC_KEYS.contains(&key.as_str())
        })
}

/// The tier's rules on a part's file contents (module docs): for community,
/// every Markdown file must run nothing (`community_markdown_runs_code`);
/// other paths are refused by [`check_tier`]. Nothing for official.
pub fn check_tier_content(tier: Tier, files: &[(&str, &[u8])]) -> Vec<Problem> {
    match tier {
        Tier::Official => Vec::new(),
        Tier::Community => files
            .iter()
            .filter(|(path, _)| crate::case_key(path).ends_with(".md"))
            .filter(|(_, bytes)| std::str::from_utf8(bytes).map_or(true, markdown_runs_code))
            .map(|(path, _)| community("community_markdown_runs_code", path))
            .collect(),
    }
}

/// The tier's rules for a part (module docs): every problem, none when the
/// part may be published or used at `tier`. `scan_findings` is what
/// [`crate::scan`] found for the part (empty for a base, which has no
/// files).
pub fn check_tier(manifest: &Manifest, tier: Tier, scan_findings: &[Problem]) -> Vec<Problem> {
    let namespaced = is_namespaced_slug(&manifest.slug);
    let mut out = Vec::new();
    match tier {
        Tier::Official => {
            if namespaced {
                out.push(Problem::about(
                    ErrorCode::PartManifestInvalid,
                    "namespaced_slug_not_official",
                    &manifest.slug,
                ));
            }
        }
        Tier::Community => {
            if !namespaced {
                out.push(Problem::about(
                    ErrorCode::PartManifestInvalid,
                    "community_slug_not_namespaced",
                    &manifest.slug,
                ));
            }
            let kind_allowed = match manifest.kind {
                Kind::Skill | Kind::Agent | Kind::Rule | Kind::Command | Kind::Base => true,
                Kind::Hook | Kind::Mcp | Kind::Adapter => false,
            };
            if !kind_allowed {
                out.push(community(
                    "community_kind_not_allowed",
                    manifest.kind.as_str(),
                ));
            }
            // No capability at all: `fs-write` too (a script beside
            // Markdown could be run by a front matter hook).
            for cap in &manifest.capabilities {
                out.push(community("community_capability_not_allowed", cap.as_str()));
            }
            for f in manifest.files.iter().filter(|f| not_text_path(f)) {
                out.push(community("community_file_not_allowed", f));
            }
            for finding in scan_findings {
                let what = match &finding.subject {
                    Some(s) => format!("{} {s}", finding.reason),
                    None => finding.reason.to_owned(),
                };
                out.push(community("community_scan_flagged", &what));
            }
        }
    }
    out
}

/// [`check_tier`] for a part the builder was given (its verified manifest,
/// files and digest): a community part is scanned here again, so a row
/// published before a stricter scan, or changed in the database, cannot
/// slip through.
pub(crate) fn check_source(
    manifest: Manifest,
    tier: Tier,
    files: &[(String, Vec<u8>)],
    digest: Digest,
) -> Vec<Problem> {
    match tier {
        Tier::Official => check_tier(&manifest, tier, &[]),
        Tier::Community => {
            let mut part_files: Vec<PartFile> = files
                .iter()
                .map(|(path, content)| PartFile {
                    path: path.clone(), // clone: the scanned part owns it
                    sha256: sha256(content),
                    content: content.clone(), // clone: as above
                })
                .collect();
            part_files.sort_by(|a, b| a.path.cmp(&b.path));
            let part = Part {
                manifest,
                files: part_files,
                digest,
            };
            // A community part names no MCP host: nothing is allowed.
            let findings = scan(&part, &ScanPolicy::default());
            let mut out = check_tier(&part.manifest, tier, &findings);
            let contents: Vec<(&str, &[u8])> = part
                .files
                .iter()
                .map(|f| (f.path.as_str(), f.content.as_slice()))
                .collect();
            out.append(&mut check_tier_content(tier, &contents));
            out
        }
    }
}
