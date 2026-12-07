//! Publish tiers (plan 16 §10.1, ADR-0032 Amendment 2026-12-04).
//!
//! - **official**: published through the two-person review (A4/A5).
//! - **community**: published by the part's owner alone, unreviewed. Only
//!   text: kinds skill / agent / command / rule / base, no capability, no
//!   static-scan finding, and every file on the allow-list of
//!   [`crate::community`] (paths per kind, strict front matter, plain
//!   body) — `FG-AGENT-0018`. Its slug is namespaced (`@user/name`); an
//!   official slug never is.
//!
//! The tier is part of the signed statement, so it cannot be changed after
//! publication: the v2 statement is `"forge-agent-part-signature-v2\0"`
//! ‖ `"tier=<tier>\0"` ‖ the 32 digest bytes. A v1 statement (every part
//! signed before B1: [`crate::SIGNATURE_DOMAIN`] ‖ digest) carries no tier
//! and verifies as official only.

use forge_errors::ErrorCode;

use crate::community::{content_problems, path_allowed};
use crate::destructive::destructive_problems;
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

/// The tier's rules on a part's file contents (module docs): for community,
/// each file must pass the allow-list of [`crate::community`] (strict front
/// matter, plain text, no shell line, no import) and hold no destructive
/// instruction ([`crate::destructive`], ADR-0032 Amendment 2026-12-07).
/// Nothing for official.
/// The builder and `verify_lock` both call this one function.
pub fn check_tier_content(
    manifest: &Manifest,
    tier: Tier,
    files: &[(&str, &[u8])],
) -> Vec<Problem> {
    match tier {
        Tier::Official => Vec::new(),
        Tier::Community => files
            .iter()
            .flat_map(|(path, bytes)| {
                let mut out = content_problems(manifest.kind, path, bytes);
                out.append(&mut destructive_problems(path, bytes));
                out
            })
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
            for f in manifest
                .files
                .iter()
                .filter(|f| !path_allowed(manifest.kind, &manifest.slug, f))
            {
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
            out.append(&mut check_tier_content(&part.manifest, tier, &contents));
            out
        }
    }
}
