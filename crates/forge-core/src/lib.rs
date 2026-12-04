//! forge-core: domain primitives and runtime foundations shared by every
//! server-side crate. Depends on `forge-errors` and the pure crates below it
//! (`forge-agent`, `forge-doc`; CLAUDE.md §3.9).

pub mod act_as;
// Plan 16 A3: the server's agent part signing keys (ADR-0032).
pub mod agent_signing;
// Plan 17 P17-2 (ADR-0034): the AI evaluation report and its gates.
pub mod ai_assets;
// Plan 20 W1 (ADR-0040 §5): the project wiki link.
pub mod ai_eval;
pub mod approval;
// ADR-0038 §3 (step C): approvers chosen by organisation, named people and delegation.
pub mod approver;
pub mod audit_details;
pub mod authenticator;
pub mod auto_merge;
pub mod wiki;
// M4 C14: the deterministic autofix (ADR-0017 Amendment C14).
pub mod autofix;
pub mod checks;
pub mod config;
pub mod cursor;
pub mod dedup_key;
// M4 C11: deployments (tiers, states, target checks, audit details).
pub mod deploy;
pub mod discussion;
pub mod doc_lint_migration;
// Plan 13 stage 4 part A: document revisions and edit claims.
pub mod doc_revision;
// M4 C2: a person's change to a CI pipeline (audit details).
pub mod event_type;
pub mod pipeline;
// ── M3 I1c: the event feed's visible set and cursor position ──
pub mod feed;
// 2026-11-12: the one-time history import of an empty repository.
pub mod history_import;
pub mod improve_draft;
// ── end M3 I1c ──
pub mod ids;
pub mod integration;
pub mod list_page;
// Plan 19 L5-1 (ADR-0039): the local LLM's contract (pure).
pub mod llm;
pub mod merge;
pub mod merge_conditions;
/// Plan 18 S4 (ADR-0037 (c)): changed-path sets and `may_interact`.
pub mod merge_paths;
pub mod merge_queue;
pub mod merge_request;
pub mod merge_results;
pub mod mirror;
pub mod move_details;
pub mod namespace_path;
pub mod namespace_resolver;
// ── M3 N1: notification kinds and delivery states ──
pub mod notification;
// ADR-0036: the PFS portal's widgets and news.
pub mod portal;
// ── end M3 N1 ──
#[cfg(any(test, feature = "test-support"))]
pub mod path_vectors;
pub mod push;
pub mod push_log;
pub mod readiness;
pub mod ref_name;
pub mod ref_pattern;
pub mod ref_protection;
// ── M3 X1: `.forge/repo.yml` and its spec references ──
pub mod repo_config;
// ── end M3 X1 ──
pub mod repository;
pub mod request_id;
pub mod risk;
pub mod role;
pub mod scope;
// Plan 20 K2 (ADR-0040): the search index's kinds, candidates and reader port.
pub mod search;
// Plan 20 K1 (ADR-0040): the search tokenizer (NFKC, Japanese 2-grams).
pub mod search_text;
pub mod session_token;
pub mod spec_version;
// M4 C13: people's SSH public keys (ADR-0033 §2).
pub mod ssh_key;
// ── M3 X4: requirement blocks, `@req` tags, the index, spec-lint and spec-trace ──
pub mod req_tags;
// Moved to forge-doc (plan 13 stage 2 MR1); the path stays for every caller.
pub use forge_doc::spec_doc;
pub mod spec_index;
// ── end M3 X4 ──
pub mod telemetry;
pub mod token;
// Plan 24 P1: connecting a PC by a device authorization (ADR-0044).
pub mod device_code;
// Plan 18 S1: the document lint of a merge-queue train (ADR-0037 (b)).
pub mod train_lint;
// M4 C3: the runner's and the job's tokens (ADR-0029 §1).
pub mod ci_token;
// M4 C6: CI variables (secrets) and their masking (ADR-0029 C6).
pub mod ci_secret;
// M4 C6: CI artifacts (paths, limits, retention).
pub mod ci_artifact;
// M4 C12: the time rule of scheduled pipelines.
pub mod ci_schedule;
pub mod user_kind;
pub mod web_keys;
pub mod web_path;
// ── M3 I2: webhooks (ADR-0016 §8) ──
pub mod webhook;
// ── end M3 I2 ──
pub mod work_item;

pub use approval::{ApprovalRuleChange, UnapproveReason, UncountedReason};
pub use audit_details::{
    AuditDetails, ChangedField, IdentityLinkVia, ServiceAccountField, SessionRevokeReason,
};
pub use authenticator::{
    Authenticator, CiAuthFuture, CiIdentity, CiJobTokenState, SessionAuthenticator,
    SessionIdentity, SshKeyAuthFuture, SshKeyIdentity, TokenIdentity,
};
pub use checks::{
    CheckConclusion, CheckResultsSource, CheckRun, CheckRunsOnHead, CheckStatus,
    MAX_CHECK_ANNOTATIONS, MAX_CHECK_RUNS_PER_COMMIT,
};
pub use cursor::CursorKeys;
pub use dedup_key::{DedupKey, DedupPart};
pub use discussion::{CommentAction, DiscussionKind, DiscussionSide};
pub use event_type::{EventType, VisibilityClass};
pub use feed::{
    DevStatusPosition, FeedBinding, FeedMaterial, FeedPosition, VisibleProject, VisibleSet,
};
pub use history_import::{
    HistoryFinding, HistoryImportChange, HistoryImportRecorded, HistoryImportUse, HistoryImports,
};
pub use ids::{
    ApprovalId, ApprovalRuleId, DiscussionId, GroupId, IntegrationId, MergeRequestId, NamespaceId,
    NoteId, ProjectId, ProtectedRefId, RepoId, TombstoneId, UserId, WebhookDeliveryId, WebhookId,
};
pub use integration::{IntegrationChange, IntegrationField, IntegrationKind};
pub use list_page::{GroupListing, GroupPageLoader, ProjectPageLoader};
pub use merge::{MergeMethod, MergeState, SourceOutcome};
pub use merge_conditions::{
    CheckName, CheckNameError, CheckNamespace, MergeRule, MergeRuleChange, MergeSettingsChange,
    MergeSettingsValues,
};
pub use merge_request::{
    AgentUpdateOrigin, CheckReason, MergeRequestChange, MergeRequestField, MergeRequestState,
    MergeRequestTransition, MergeRequestVersionChange, MergeabilityStatus, RevertDraftOutcome,
};
pub use merge_results::{Freshness, MergeCheckRuns, MergeResultRuns};
pub use move_details::{MoveSummary, RoleChange, TombstoneKind};
pub use namespace_path::{LookupPath, NamespacePath, PathSegment};
pub use namespace_resolver::{
    GroupRecord, NamespaceKind, NamespaceOwner, NamespaceResolver, ProjectAccess,
    ProjectAccessLoader, ProjectRecord, ProjectRepository, Resolution, Resolved, ResolvedTarget,
};
pub use notification::{NotificationKind, NotificationState};
pub use push::{
    ObjectId, PushRecord, PushRecorded, PushRecorder, PushReplay, PushUpdateKind, PushedCommits,
    PushedRef, Pusher, MAX_PUSHED_COMMITS, PUSH_RECORD_BUDGET,
};
pub use push_log::{PushApplied, PushAppliedRef, PUSH_APPLIED_EVENT};
pub use ref_name::RefName;
pub use ref_pattern::RefPattern;
pub use ref_protection::{ProtectionLoader, ProtectionRule, ProtectionRules};
pub use repository::RepositoryState;
pub use request_id::RequestId;
pub use role::{GroupSight, Role, Visibility};
pub use scope::Scope;
pub use user_kind::{AdminSource, UserKind};
pub use web_path::{
    log_safe_path, parse_positive_id, parse_web_path, GitRoute, InstanceRoute, ParsedPath,
    RouteWord, TailSegments,
};
pub use webhook::{
    DisableReason, WebhookChange, WebhookDeliverySet, WebhookField, WebhookMaterial,
};
pub use work_item::{
    find_refs, LinkActorKind, LinkSource, LinkTarget, LinksChangedReason, UnlinkSource, WorkItem,
    WorkItemChange, WorkItemRef, WorkItemsChanged, WORK_ITEMS_CHANGED_DEDUP,
};

#[cfg(test)]
mod audit_details_tests;
#[cfg(test)]
mod checks_tests;
#[cfg(test)]
mod cursor_tests;
#[cfg(test)]
mod dedup_key_tests;
#[cfg(test)]
mod event_type_tests;
#[cfg(test)]
mod feed_tests;
#[cfg(test)]
mod improve_draft_tests;
#[cfg(test)]
mod integration_tests;
#[cfg(test)]
mod merge_paths_tests;
#[cfg(test)]
mod merge_request_tests;
#[cfg(test)]
mod namespace_path_tests;
#[cfg(test)]
mod push_tests;
#[cfg(test)]
mod ref_pattern_tests;
#[cfg(test)]
mod repository_tests;
#[cfg(test)]
mod role_tests;
#[cfg(test)]
mod scope_tests;
#[cfg(test)]
mod session_token_tests;
#[cfg(test)]
mod token_tests;
#[cfg(test)]
mod user_kind_tests;
#[cfg(test)]
mod web_keys_tests;
#[cfg(test)]
mod web_path_tests;
#[cfg(test)]
mod webhook_tests;
#[cfg(test)]
mod work_item_tests;
