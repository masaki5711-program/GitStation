//! Route handlers, one module per resource. Register them in
//! `app::registry()` — never with `Router::route`. A handler takes
//! `(state, Dispatched<R>)`: it runs only with the registry's admitted
//! proof.

// M3 S2: the act-as confirmation and claim (ADR-0025 §5).
pub mod act_as;
// Plan 16 A7: the agent builder.
pub mod agent_builder;
// Plan 16 §11.3 P2: the builder without a project and a person's models.
pub mod agent_models;
// Plan 16 A5: the agent marketplace.
pub mod agent_parts;
// Plan 16 §11.5 P4: the instance's community-part policy.
pub mod agent_policy;
// Plan 16 §11.2 P1: browser part authoring.
pub mod assets;
pub mod auth;
pub mod part_authoring;
// M4 C9: auto-merge's mode and emergency stops.
pub mod ai_assets;
pub mod auto_merge;
pub mod llm;
// M4 C14: a project's autofix switch.
pub mod autofix;
pub mod browse;
pub mod checks;
pub mod content;
pub mod directory;
// Plan 13 Q13: the document lint migration setting.
pub mod doc_lint_migration;
// Simple editor E1: one file committed from the web, like a push.
pub mod file_commit;
// Plan 13 stage 3: the document API (the document view as JSON).
pub mod documents;
// Plan 23 phase 2: the machine translation of wiki pages and documents.
pub mod content_translations;
// Plan 20 W3: `[[wiki:…]]` resolved per viewer against the linked wiki.
pub(crate) mod doc_wiki;
// Plan 13 stage 4 part A: document revisions and edit claims.
pub mod document_revisions;
pub mod git;
pub mod git_push;
// Plan 06 D-5 safety net: whole copies (clone / fetch, archives) by agents.
pub mod groups;
pub mod health;
pub mod history;
pub mod lists;
// Plan 20 K3 (ADR-0040): the cross search.
pub mod members;
pub mod merge_queue;
pub mod merge_requests;
pub mod moves;
pub mod repo_copy;
pub mod search;
// Plan 19 L5-9: kanflow's read-only tool pack.
pub mod ai_tools;
// Plan 20 W2 / N1 (ADR-0040 §5, §6): the first commit of a created
// project, a project's wiki and a person's notes.
pub(crate) mod first_commit;
pub mod notes;
pub mod wiki;
// M3 N1: the caller's notification settings.
pub mod in_app_notifications;
pub mod namespaces;
pub mod notifications;
// ADR-0021 amendment 2026-11-20: the org claims' snapshot.
pub mod org_bindings;
pub mod org_profiles;
pub mod project_writes;
pub mod projects;
pub mod protected_ref_merge_rules;
pub mod protected_refs;
pub mod service_accounts;
// M3 I1a: integrations and project bindings.
pub mod integration_bindings;
pub mod integrations;
// M3 I1c: the event feed of an integration.
pub mod integration_dev_status;
pub mod integration_feed;
pub mod session;
pub mod shell;
// M3 X1: `.forge/repo.yml` and its spec references.
pub mod spec_refs;
pub mod specs;
// M3 X5: the context API (plan 03 §6).
pub mod context;
pub mod tokens;
// Plan 24 P2 (ADR-0044): connecting a PC.
pub mod devices;
// M4 C13: the caller's SSH keys (ADR-0033 §2).
pub mod ssh_keys;
// ADR-0038 §3.5: a person's delegation of approvals.
pub mod approval_delegation;
pub mod user_activity;
pub mod user_merge_requests;
// ADR-0036: the PFS portal's home widgets.
pub mod portal_widgets;
pub mod user_sessions;
pub mod users;
// The `gstn` CLI distribution.
pub mod clients;
// Its one-line installer scripts (public, ADR-0042).
pub mod installer;
// ── M3 O2: the push mirror's administration ──
pub mod push_mirror;
// ── end M3 O2 ──
// ── M4 C2: CI pipelines ──
pub mod pipelines;
// ── M4 C3: CI runners and the runner API ──
pub mod runners;
// M4 C4: a CI job's fetch of its pinned commit.
pub mod job_fetch;
// M4 C6: a project's CI variables (secrets).
pub mod ci_variables;
// M4 C11: deployments.
pub mod deploy;
// Plan 17 P17-7: pfs-ai-bundle releases.
pub mod ai_asset_releases;
// Plan 19 L5-7b: a stored incident diagnosis.
pub mod diagnoses;
// M4 C12: a project's pipeline schedules.
pub mod pipeline_schedules;
// M4 C6: CI artifacts (a job's upload, its needs, the project's reads).
pub mod ci_artifacts;
// ── M3 I2: project webhooks (ADR-0016 §8) ──
pub mod webhooks;
// ── end M3 I2 ──
mod write;
