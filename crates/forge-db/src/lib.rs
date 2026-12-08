//! forge-db: the PostgreSQL layer (ADR-0002, ADR-0018). Depends on
//! `forge-core` and `forge-errors` only (CLAUDE.md §3.9).
//!
//! - [`Db::connect`] opens the write pool (crate-private) and the read pool
//!   ([`ReadPool`], `forge_ro`, read-only) from
//!   `forge_core::config::DatabaseConfig` with TLS and every timeout applied
//!   (`FG-DB-0001` on failure).
//! - [`Db::connect_migrator`] opens the migration connection as
//!   `forge_owner` ([`MigratorConn`]).
//! - [`query_error`] / [`read_query_error`] map a failed statement to
//!   `FG-DB-0002` (or `FG-DB-0001` / `FG-DB-0009`).
//! - [`migrate`] / [`status`] / [`check_schema`] implement the migration
//!   policy of ADR-0014 (`FG-DB-0003` / `FG-DB-0004`).
//! - [`bootstrap`] checks what `ops/db/bootstrap/` set up (`forge doctor`).
//! - [`sequencer`] numbers the outbox (`forge.assign_seq`, `forge worker`)
//!   and reports its backlog / lag (`FG-DB-0005`).
//! - [`seal`] seals the audit log (`forge.audit_seal`, the `audit.seal`
//!   job), verifies seals and reports the seal backlog (`FG-DB-0011`,
//!   `FG-DB-0015`).
//! - [`jobs`] is the job queue with fenced leases and its runner
//!   (`FG-DB-0006` / `FG-DB-0007`).
//! - [`subscribers`] runs internal event subscribers one event per
//!   transaction with [`subscribers::DerivedTx`] (`FG-DB-0008`).
//! - [`users`] creates (with the personal namespace) and disables users
//!   (`FG-REPO-0007`..`0009`, `FG-AUTH-0005`..`0007`).
//! - [`groups`] creates groups and changes their direct members; [`roles`]
//!   loads a user's roles on a group or project (`MemberRoles`, the one
//!   role computation, ADR-0010).
//! - [`projects`] creates a project with its namespace, repository, first
//!   Owner and provisioning job (`FG-REPO-0014`); [`repositories`] holds
//!   the provisioning job's definition and records applied pushes
//!   (`record_push`, `forge_core::PushRecorder`); [`protected_refs`] loads
//!   the push's rule snapshot (`rules_for`, `forge_core::ProtectionLoader`).
//! - [`namespaces`] moves a namespace subtree (D5: `projects::move_decided`,
//!   `groups::move_decided`, `users::rename_decided`; `FG-REPO-0015`,
//!   `FG-REPO-0018`); [`tombstones`] releases a tombstone
//!   (`release_decided`).
//! - [`resolve`] implements `forge_core::NamespaceResolver` and
//!   `ProjectAccessLoader` on [`Db`]: path (or project id) → target and the
//!   viewer's authorization inputs in one statement (`FG-DB-0021`).

// ── M1 phase 8b MR7a: authorization facts inside a write transaction ──
pub mod access;
// M3 S2: acting for a person (ADR-0025).
pub mod act_as;
// ── end M1 phase 8b MR7a ──
#[cfg(test)]
mod audited_doctor_tests;
#[cfg(test)]
mod audited_edge_tests;
#[cfg(test)]
mod audited_tests;
pub mod bootstrap;
pub mod change;
mod error_map;
pub mod jobs;
mod migrate;
mod migrator;
mod options;
mod pool;
#[cfg(test)]
mod ro_ledger_tests;
#[cfg(test)]
mod schema_tests;
// ── C8 ──
pub mod seal;
// ── end C8 ──
pub mod sequencer;
// ── C5: event subscribers and DerivedTx (ADR-0016 §6, §7) ──
pub mod subscribers;
pub mod wake;
// ── end C5 ──
// ── D1: users and namespaces ──
pub mod namespaces;
pub mod users;
#[cfg(test)]
mod users_constraint_tests;
#[cfg(test)]
mod users_schema_tests;
// ── end D1 ──
// ── D2: groups and their members ──
pub mod groups;
#[cfg(test)]
mod groups_schema_tests;
pub mod roles;
// ── end D2 ──
// ── D3: personal access tokens ──
pub mod tokens;
// Plan 24 P1: connected PCs and their device authorizations (ADR-0044).
pub mod devices;
// M4 C13: people's SSH public keys (ADR-0033 §2).
pub mod ssh_keys;
// ── end D3 ──
// ── M3 S0: service accounts (ADR-0019 Addendum S0) ──
pub mod service_accounts;
// ── end M3 S0 ──
// ── M3 I1a: integrations and project bindings (plan 11 §5 I1) ──
pub mod integrations;
// ── end M3 I1a ──
// ── M3 I1b: work items, their links and the work-item-sync subscriber ──
pub mod work_items;
// ── end M3 I1b ──
// ── M3 I2: webhooks and their deliveries (ADR-0016 §8) ──
pub mod webhooks;
// ── end M3 I2 ──
// ── M3 I1c: the event feed of an integration, retention and the epoch ──
pub mod feed;
// ── end M3 I1c ──
// ── M2 MR3: web sessions (ADR-0021 §5) ──
pub mod sessions;
// ── end M2 MR3 ──
// ── M2 MR4: OIDC identities (ADR-0021 §4) ──
pub mod identities;
// ── end M2 MR4 ──
// ── ADR-0021 amendment 2026-11-20: the org claims' snapshot ──
pub mod org_profiles;
// ── ADR-0038 §1: the copy of the PFS organisation master ──
pub mod org_master;
// ── ADR-0038 §2: org bindings (access by organisation) ──
pub mod org_bindings;
// ── D4: projects, repositories, project members, protected refs ──
pub mod projects;
#[cfg(test)]
mod projects_schema_tests;
pub mod repositories;
// 2026-11-12: the one-time history import allowance (ADR-0008 amendment).
pub mod history_imports;
// ── end D4 ──
// ── D4 MR5: protected ref rules ──
pub mod protected_refs;
// ── end D4 MR5 ──
// ── M1 phase 8 MR3: the namespace resolver ──
pub mod resolve;
// ── end M1 phase 8 MR3 ──
// ── M1 phase 8b MR7b: list page scans ──
pub mod lists;
// ── end M1 phase 8b MR7b ──
// Plan 20 K2 (ADR-0040): the search index, its subscriber and reader.
pub mod search;
// ── M1 phase 8b MR8: direct member lists ──
pub mod members;
// ── end M1 phase 8b MR8 ──
// ── D5 MR2: namespace moves and tombstone releases ──
pub mod tombstones;
// ── end D5 MR2 ──
// ── M3 R1a: merge requests (ADR-0024; the SQL of forge-review) ──
pub mod review;
// ── end M3 R1a ──
// ── M3 C1: check runs and namespace grants (ADR-0024 §10) ──
pub mod checks;
// ── end M3 C1 ──
// ── M3 O3: the repository maintenance ledger and schedule ──
pub mod maintenance;
// M3 O2: the push mirror to GitLab.
pub mod mirror;
// ── end M3 O3 ──
// ── M3 N1: notifications ──
pub mod notify;
// ── end M3 N1 ──
// ── M3 O1: backup and restore ──
pub mod restore;
// ── M4 C2: CI pipelines and jobs (plan 14 §4.1) ──
pub mod pipelines;
// ADR-0036: the PFS portal's news outbox and widget reads.
pub mod portal;
// M4 C14: the deterministic autofix (ADR-0017 Amendment C14).
pub mod autofix;
// ── M4 C3: CI runners, job tokens and logs (plan 14 §4.1) ──
pub mod ci_runners;
// M4 C5: the CI outputs (logs, fingerprints, diagnosis, ci/pipeline).
pub mod ci_outputs;
// M4 C6: CI variables (secrets).
pub mod ci_variables;
// M4 C11: deployments (environments, targets, requests, approvals, the worker).
pub mod deploy;
// M4 C12: pipeline schedules.
pub mod ci_schedules;
// M4 C12: specification releases (plan 04 §6 spec-publish).
pub mod spec_releases;
// M4 C6: CI artifacts (the rows; the files are forge-pipelines').
pub mod ci_artifacts;
// Plan 17 P17-2: the forge/ai-eval check (ADR-0034).
pub mod ci_ai_eval;
// Plan 17 P17-3 (ADR-0035): a project's ai_assets.enabled.
pub mod ai_assets;
// Plan 16 A3 (ADR-0032): the agent marketplace's tables and guards.
pub mod agent_marketplace;
// Plan 16 A7 (ADR-0032 Amendment A7): the builder's reads and records.
pub mod agent_builder;
// Plan 16 §11.3 P2: a person's agent models and their versions.
pub mod agent_models;
// Plan 16 §11.5 P4: the instance's community-part policy.
pub mod agent_policy;
// Plan 19 L5-2 (ADR-0039): the local LLM's requests, advice and feedback.
pub mod llm;
// Plan 20 W1 (ADR-0040 §5): a project's wiki link.
pub mod wikis;
// Plan 20 N1 (ADR-0040 §6): a person's notes pointer.
pub mod notes;
// ── end M3 O1 ──
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
mod test_support_tests;

pub use error_map::{query_error, read_query_error};
pub use migrate::{check_schema, migrate, status, SchemaStatus, MIGRATOR};
pub use migrator::MigratorConn;
pub use pool::{Db, ReadPool};
