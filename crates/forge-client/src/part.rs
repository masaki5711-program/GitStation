//! `gstn part …` and `gstn agent keys` (plan 16 §6 A5, ADR-0032 Amendment
//! A5): the agent marketplace's catalog and public keys (`read_api`).
//!
//! - `gstn part list [--kind K] [--channel C] [--q TEXT]`: the catalog.
//! - `gstn part view <slug> [<version>]`: a part's versions, or one version
//!   with its files.
//! - `gstn part publish|promote|revoke`: these are decided only in a
//!   person's web session (ADR-0032 Amendment A4 §8: a token, an agent's
//!   included, is refused). gstn sends nothing and names the page.
//! - `gstn part publish --community <name> [--project P --version V]
//!   [--open]` (ADR-0032 Amendment 2026-12-07): with a project and a
//!   version, checks with read APIs that the project and the tag
//!   `<name>/v<version>` exist, then names (and with --open opens) the
//!   pre-filled web form. It never calls the publish endpoint: a person
//!   presses publish.
//! - `gstn part check <dir> [--community]`: the publish checks on a part
//!   directory, local and offline (part.toml, the static scan, the tier's
//!   rules — for community the allow-list and the destructive-instruction
//!   rules, FG-AGENT-0018).
//! - `gstn part import`: seeding parts, local only (`part_import`, A6).
//! - `gstn agent keys`: the registered public keys; `--json` prints the
//!   `agent-keys.json` that `gstn agent verify` reads from the gstn
//!   configuration directory.

use std::path::Path;

use forge_agent::{check_tier, check_tier_content, parse_part, scan, ScanPolicy, Tier};
use forge_errors::ErrorCode;
use serde_json::{json, Value};

use crate::app::{emit, EnvFn, Io};
use crate::cli::{Cli, PartCommand};
use crate::error::Result;
use crate::error::{ClientError, Exit};
use crate::hosting::{call, client};
use crate::http::Method;

/// The marketplace page of a part (plan 16 §6, A8).
fn page(slug: &str) -> String {
    format!("{}/{slug}", page_root())
}

/// The marketplace catalog page.
fn page_root() -> &'static str {
    "/-/marketplace"
}

fn version_line(v: &Value) -> String {
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("-").to_owned();
    let capabilities = v
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    format!(
        "{} {} [{}] {} {} {capabilities}",
        s("slug"),
        s("version"),
        s("channel"),
        s("state"),
        s("digest"),
    )
}

/// A slug or version safe in an API path (the server checks again):
/// `[0-9A-Za-z.-]`, 1..=64, not `.` or `..`.
fn path_word(raw: &str) -> Result<&str> {
    let ok = (1..=64).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && raw != "."
        && raw != "..";
    if ok {
        Ok(raw)
    } else {
        Err(crate::error::ClientError::local(
            forge_errors::ErrorCode::CliInputFailed,
            "reason=invalid_slug_or_version",
        ))
    }
}

/// `gstn part …` (module docs).
pub fn part(cli: &Cli, cmd: &PartCommand, env: EnvFn<'_>, io: &mut Io<'_>) -> Result<()> {
    match cmd {
        PartCommand::Import {
            from,
            format,
            out,
            only,
            mcp_allowed_hosts,
            declare_from_scan,
        } => crate::part_import::import(
            cli,
            io,
            &crate::part_import::ImportArgs {
                from,
                format,
                out: out.as_deref(),
                only: only.as_deref(),
                mcp_allowed_hosts: mcp_allowed_hosts.as_deref().unwrap_or(&[]),
                declare_from_scan: declare_from_scan.as_deref().unwrap_or(&[]),
            },
        ),
        PartCommand::List { kind, channel, q } => {
            let c = client(cli, env, io)?;
            let mut query = Vec::new();
            for (key, value) in [("kind", kind), ("channel", channel), ("q", q)] {
                if let Some(v) = value {
                    query.push((key.to_owned(), v.clone())); // clone: the query owns it
                }
            }
            let out = call(&c, Method::Get, "/api/v1/agent-parts", &query, None)?;
            let lines: Vec<String> = out
                .get("parts")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .map(|p| match p.get("latest").filter(|l| !l.is_null()) {
                            Some(latest) => version_line(latest),
                            None => format!(
                                "{} (no live version)",
                                p.get("slug").and_then(Value::as_str).unwrap_or("-")
                            ),
                        })
                        .collect()
                })
                .unwrap_or_default();
            let human = if lines.is_empty() {
                "no agent parts".to_owned()
            } else {
                lines.join("\n")
            };
            emit(io, cli, out, &human)
        }
        PartCommand::View { slug, version } => {
            // Plan 16 §10.1 B4: a community part `@<user>/<name>` has its own routes.
            let base = match slug.strip_prefix('@').and_then(|r| r.split_once('/')) {
                Some((user, name)) => format!(
                    "/api/v1/community-parts/{}/{}",
                    path_word(user)?,
                    path_word(name)?
                ),
                None => format!("/api/v1/agent-parts/{}", path_word(slug)?),
            };
            if let Some(v) = version {
                path_word(v)?;
            }
            let c = client(cli, env, io)?;
            match version {
                None => {
                    let out = call(&c, Method::Get, &base, &[], None)?;
                    let human = out
                        .get("versions")
                        .and_then(Value::as_array)
                        .map(|vs| vs.iter().map(version_line).collect::<Vec<_>>().join("\n"))
                        .unwrap_or_default();
                    emit(io, cli, out, &human)
                }
                Some(v) => {
                    let path = format!("{base}/versions/{v}");
                    let out = call(&c, Method::Get, &path, &[], None)?;
                    let mut human = out.get("version").map(version_line).unwrap_or_default();
                    let files = out.get("files").and_then(Value::as_array);
                    for f in files.into_iter().flatten() {
                        let s = |k: &str| f.get(k).and_then(Value::as_str).unwrap_or("-");
                        human.push_str(&format!("\n  {} {} {}", s("mode"), s("sha256"), s("path")));
                    }
                    emit(io, cli, out, &human)
                }
            }
        }
        PartCommand::Publish {
            slug,
            community: true,
            project,
            version,
            open,
        } => community_publish(
            cli,
            env,
            io,
            &CommunityPublish {
                name: slug,
                project: project.as_deref(),
                version: version.as_deref(),
                open: *open,
            },
        ),
        PartCommand::Check { dir, community } => check(cli, io, dir, *community),
        PartCommand::Publish { slug, .. }
        | PartCommand::Promote { slug }
        | PartCommand::Revoke { slug } => {
            let what = match cmd {
                PartCommand::Publish { .. } => "publish",
                PartCommand::Promote { .. } => "promote",
                PartCommand::Revoke { .. }
                | PartCommand::List { .. }
                | PartCommand::View { .. }
                | PartCommand::Check { .. }
                | PartCommand::Import { .. } => "revoke",
            };
            let path = page(slug);
            let human = format!(
                "{what} is decided only in a web session of a person (a token is refused): open {path} on the server"
            );
            let out = json!({
                "action": what,
                "web_session_only": true,
                "page": path,
            });
            emit(io, cli, out, &human)
        }
    }
}

/// `gstn part check` (module docs): every problem publishing at the tier
/// would find, exit 1 on any.
fn check(cli: &Cli, io: &mut Io<'_>, dir: &Path, community: bool) -> Result<()> {
    let entries = crate::agent::read_part_dir(dir)?;
    let shown = dir.display().to_string();
    let tier = if community {
        Tier::Community
    } else {
        Tier::Official
    };
    let (part, problems) = match parse_part(&entries) {
        Ok(part) => {
            // A community part names no MCP host: nothing is allowed.
            let findings = scan(&part, &ScanPolicy::default());
            let mut problems = match tier {
                // The community rules turn every finding into a refusal.
                Tier::Community => check_tier(&part.manifest, tier, &findings),
                Tier::Official => {
                    let mut p = findings;
                    p.append(&mut check_tier(&part.manifest, tier, &[]));
                    p
                }
            };
            let contents: Vec<(&str, &[u8])> = part
                .files
                .iter()
                .map(|f| (f.path.as_str(), f.content.as_slice()))
                .collect();
            problems.append(&mut check_tier_content(&part.manifest, tier, &contents));
            (Some(part), problems)
        }
        Err(problems) => (None, problems),
    };
    let value = json!({
        "part": shown,
        "tier": tier.as_str(),
        "slug": part.as_ref().map(|p| p.manifest.slug.clone()),
        "kind": part.as_ref().map(|p| p.manifest.kind.as_str()),
        "version": part.as_ref().map(|p| p.manifest.version.clone()),
        "files": part.as_ref().map_or(0, |p| p.files.len()),
        "problems": problems.iter().map(crate::agent::problem_json).collect::<Vec<_>>(),
    });
    let summary = match &part {
        Some(p) => format!(
            "{} {} {}: passes the {} checks ({} file(s)); checked offline.",
            p.manifest.kind.as_str(),
            p.manifest.slug,
            p.manifest.version,
            tier.as_str(),
            p.files.len()
        ),
        None => format!("{shown}: not a valid part."),
    };
    crate::agent::report(cli, io, value, &problems, &summary)
}

struct CommunityPublish<'a> {
    name: &'a str,
    project: Option<&'a str>,
    version: Option<&'a str>,
    open: bool,
}

/// A project path as the web form takes it: `seg(/seg)+`, each segment
/// `[A-Za-z0-9][A-Za-z0-9._-]*`, at most 255 bytes.
fn is_project_path(p: &str) -> bool {
    let mut segments = 0;
    let ok = p.len() <= 255
        && p.split('/').all(|seg| {
            segments += 1;
            seg.bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric())
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        });
    ok && segments >= 2
}

/// `x.y.z`, digits only.
fn is_version(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| (1..=9).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
}

fn usage(reason: &str) -> ClientError {
    ClientError::local(ErrorCode::CliUsageInvalid, format!("reason={reason}"))
}

fn target_missing(reason: &str, project: &str, tag: &str) -> ClientError {
    ClientError::local(
        ErrorCode::CliPublishTargetMissing,
        format!("reason={reason} project={project} tag={tag}"),
    )
}

/// The project's id and its path as the server knows it (a moved project:
/// the new path), or `CliPublishTargetMissing`.
fn resolve_project(c: &crate::http::ApiClient, project: &str, tag: &str) -> Result<(i64, String)> {
    let q = [("path".to_owned(), project.to_owned())];
    let ns = match call(c, Method::Get, crate::infer::RESOLVE_PATH, &q, None) {
        Ok(ns) => ns,
        Err(e) if e.exit() == Exit::NotFound => {
            return Err(target_missing("project_not_found", project, tag))
        }
        Err(e) => return Err(e),
    };
    let kind = ns.get("kind").and_then(Value::as_str).unwrap_or("-");
    if kind != "project" {
        return Err(target_missing(
            &format!("not_a_project kind={kind}"),
            project,
            tag,
        ));
    }
    let id = ns
        .get("project_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| {
            ClientError::local(
                ErrorCode::CliResponseInvalid,
                "reason=resolution_without_project_id",
            )
        })?;
    // The server's path goes into the form's address: only when it has the
    // form's shape (else the path given, which was checked).
    let path = ns
        .get("canonical_path")
        .and_then(Value::as_str)
        .filter(|p| is_project_path(p))
        .unwrap_or(project)
        .to_owned();
    Ok((id, path))
}

/// `gstn part publish --community` (module docs). Never publishes.
fn community_publish(
    cli: &Cli,
    env: EnvFn<'_>,
    io: &mut Io<'_>,
    a: &CommunityPublish<'_>,
) -> Result<()> {
    // Plan 16 §10.1 B4: the community publish form of the catalog; decided
    // only in the owner's web session, like the official path.
    let name = path_word(a.name)?;
    let mut query = vec![
        ("publish".to_owned(), "community".to_owned()),
        ("name".to_owned(), name.to_owned()),
    ];
    let mut checked = Value::Null;
    let mut c = None;
    if let (Some(project), Some(version)) = (a.project, a.version) {
        let project = project.trim_matches('/');
        if !is_project_path(project) {
            return Err(usage("project_path_invalid (group/project)"));
        }
        if !is_version(version) {
            return Err(usage("version_invalid (x.y.z)"));
        }
        let client_ = client(cli, env, io)?;
        let tag = format!("{name}/v{version}");
        let (id, path) = resolve_project(&client_, project, &tag)?;
        // The resolve route takes a URL tail (short ref name, then a path),
        // never a full `refs/…` name; the exact check below tells the tag
        // from a branch or a longer match of the same name.
        let full = format!("refs/tags/{tag}");
        let resolved = match call(
            &client_,
            Method::Get,
            &format!("/api/v1/projects/{id}/repository/resolve"),
            &[("spec".to_owned(), tag.clone())], // clone: named in errors below
            None,
        ) {
            Ok(r) => r,
            Err(e) if e.exit() == Exit::NotFound => {
                return Err(target_missing("tag_not_found", &path, &tag))
            }
            Err(e) => return Err(e),
        };
        let rev = resolved.get("ref");
        let field = |k: &str| rev.and_then(|r| r.get(k)).and_then(Value::as_str);
        let exact = field("type") == Some("tag")
            && field("full_name") == Some(full.as_str())
            && resolved.get("path").and_then(Value::as_str) == Some("");
        if !exact {
            return Err(target_missing("tag_not_found", &path, &tag));
        }
        // The commit the tag was checked at: the form shows it and sends it
        // back, and the server refuses a tag moved since (FG-AGENT-0019).
        let commit = field("commit")
            .filter(|c| {
                (c.len() == 40 || c.len() == 64)
                    && c.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            .ok_or_else(|| {
                ClientError::local(ErrorCode::CliResponseInvalid, "reason=tag_commit_invalid")
            })?
            .to_owned();
        checked = json!({
            "project_id": id,
            "project": path,
            "tag": tag,
            "commit": commit,
        });
        query.push(("project".to_owned(), path));
        query.push(("version".to_owned(), version.to_owned()));
        query.push(("commit".to_owned(), commit));
        c = Some(client_);
    }
    // The values were checked above: only [A-Za-z0-9._/-] (and a hex commit) reach the address.
    let page = format!(
        "{}?{}",
        page_root(),
        query
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&")
    );
    let opened = if a.open {
        let c = match c {
            Some(c) => c,
            None => client(cli, env, io)?,
        };
        let url = c.url_for(page_root(), &query)?;
        crate::setup::open_browser(&url, env)
    } else {
        false
    };
    let mut human = format!(
        "publish (community) is decided only in your own web session (a token is refused): open {page} on the server and press publish"
    );
    if !checked.is_null() {
        human = format!(
            "project {} and tag {} found. {human}",
            checked["project"].as_str().unwrap_or("-"),
            checked["tag"].as_str().unwrap_or("-")
        );
    }
    if a.open {
        human.push_str(if opened {
            "\nopened in the browser."
        } else {
            "\nno browser could be opened: open the address yourself."
        });
    }
    let out = json!({
        "action": "publish",
        "tier": "community",
        "web_session_only": true,
        "page": page,
        "checked": checked,
        "opened": opened,
    });
    emit(io, cli, out, &human)
}

/// `gstn agent keys` (module docs).
pub fn keys(cli: &Cli, env: EnvFn<'_>, io: &mut Io<'_>) -> Result<()> {
    let c = client(cli, env, io)?;
    let out = call(&c, Method::Get, "/api/v1/agent-keys", &[], None)?;
    let human = out
        .get("keys")
        .and_then(Value::as_array)
        .map(|keys| {
            keys.iter()
                .map(|k| {
                    let s = |f: &str| k.get(f).and_then(Value::as_str);
                    let state = if s("revoked_at").is_some() {
                        "revoked"
                    } else if s("retired_at").is_some() {
                        "retired"
                    } else {
                        "current"
                    };
                    format!(
                        "{} {} {state}",
                        s("kid").unwrap_or("-"),
                        s("public_key").unwrap_or("-")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    emit(io, cli, out, &human)
}
