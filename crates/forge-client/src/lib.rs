//! `forge-client`: the typed client for REST API v1 and the `gstn` CLI built
//! on it (plan 01 §3.11, M1 phase 8b plan "gstn series").
//!
//! Dependency decision (CLAUDE.md §3.9, ADR-0020 and its Amendment, ADR-0026
//! §8): this crate is a *client*, outside the server's layering. It depends on
//! `forge-errors` — the generated registry of `FG-…` codes and their messages,
//! which both sides must agree on — and on `forge-doc`, the pure document
//! parsing, formatting and lint `gstn doc` shares with the server's
//! `forge/doc-lint` — and on `forge-ci`, the pure `.forge-ci.yml` lint and
//! plan of `gstn ci` (contract 9, ADR-0020 Amendment M4 C1) — and on
//! `forge-agent`, the pure agent part checks of `gstn agent verify`
//! (contract 9, ADR-0032) — and on `forge-edge`, the pure edge release
//! verification of `gstn edge release verify` (contract 9, ADR-0041); on
//! no server crate (no `forge-core`, `forge-db`,
//! `forge-auth`, `forge-web`): it talks to the server over HTTP and nothing
//! else. No server crate may depend on it. `Cargo.toml` of the server crates
//! is checked by `client_depends_only_on_forge_errors_and_forge_doc` below.

/// The pure `.forge-ci.yml` parse and lint, re-exported for the runner
/// binary (M4 C4, contract 9: `forge-runner` depends on forge-client, not
/// on forge-ci directly).
pub use forge_ci;

/// The pure agent part checks, re-exported for the runner binary (plan 16
/// A5b: the server-decided hook test job is built from
/// `forge_agent::hook_test`, never from the repository).
pub use forge_agent;

pub mod activity;
pub mod admin;
// Plan 16 A1 (ADR-0032): `gstn agent verify`, local only.
pub mod agent;
// Plan 16 §11.3 P2: `gstn agent export|install`.
pub mod agent_install;
// Plan 16 A5: `gstn part`, `gstn agent keys`.
pub mod ai_asset;
pub mod app;
pub mod browse;
pub mod checks;
pub mod ci;
pub mod part;
// Plan 16 A6: `gstn part import`, local only.
pub mod part_import;
// Plan 16 A7: `gstn agent status|recommend|preview|apply`.
pub mod builder;
// Plan 21 E1 (ADR-0041): `gstn edge release verify`, local only.
pub mod cli;
pub mod config;
pub mod conflicts;
pub mod coverage;
pub mod credential;
pub mod edge;
// Plan 13 stage 2: `gstn doc fmt` / `gstn doc lint` (local only).
pub mod doc;
pub mod doctor;
pub mod error;
pub mod gitcfg;
pub mod hosting;
pub mod http;
/// Plan 24 P5: the project of the current git repository.
pub mod infer;
pub mod integrations;
pub mod mr_ai_review;
pub mod mr_approvals;
pub mod mr_conditions;
pub mod mr_discussions;
pub mod mr_merge;
pub mod mr_revert;
pub mod mr_run_pipeline;
pub mod mr_work_items;
pub mod notifications;
// Plan 19 L5-7b: operator reads (the incident diagnosis).
pub mod ops;
pub mod registry;
pub mod review;
pub mod search;
pub mod self_install;
/// Plan 24 P4: `gstn setup`, PC token renewal.
pub mod setup;
pub mod specs;
// Plan 20 N1: a person's notes.
pub mod note;
// Plan 20 W2: a project's wiki.
pub mod wiki;
// M3 X5: the context API and the MCP server; its tools are the agent tools
// manifest (docs/api/agent-tools.toml).
pub mod agent_tools;
pub mod context;
pub mod mcp;
pub mod store;
// M3 I2: project webhooks.
pub mod webhooks;
// M4 C6: a project's CI variables (secrets).
pub mod ci_variables;
// M4 C11: deployments.
pub mod deploy;
// M4 C12: pipeline schedules.
pub mod pipeline_schedules;
// M4 C6: `gstn pipeline artifact-download`.
pub mod pipeline_artifacts;
// M3 O2: the push mirror to GitLab.
pub mod mirror;
// M4 C2: CI pipelines.
pub mod merge_queue;
// M4 C9: auto-merge.
pub mod auto_merge;
pub mod llm;
// M4 C14: the deterministic autofix.
pub mod autofix;
pub mod pipelines;
// Plan 13 Q13: the document lint migration setting.
pub mod doc_migration;
// Plan 13 stage 4 part A: document revisions and edit claims.
pub mod doc_revision;
pub mod doc_view;

#[cfg(test)]
mod agent_tools_tests;
#[cfg(test)]
mod tests;
