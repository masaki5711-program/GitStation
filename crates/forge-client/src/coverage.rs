//! C-1: every REST route is reachable from gstn or listed as planned.
//!
//! `docs/authz/routes.generated.json` is the route registry (generated from
//! the server's). The table below states, per `/api/v1` route, how gstn covers
//! it. The test `every_api_route_is_covered_or_planned` fails when the server
//! gains a route that is not in this table (the C-1 gate), or when the table
//! names a route the server no longer has.
//!
//! Commands that call no route at all are listed in [`LOCAL_COMMANDS`] with
//! why (e.g. `doc fmt` / `doc lint`, plan 13 stage 2: they work on the
//! working tree and never contact the server); the test
//! `commands_without_a_route_are_local` keeps that list exact.
//!
//! Every route is already callable through `gstn api` (C-6); `Command` means a
//! dedicated command exists, `Planned` names the series that adds it, and
//! `BrowserOnly` marks a route only a web session can use (gstn holds a
//! token, so it has no command for it; M2 MR3).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// A dedicated command exists (name in the registry).
    Command(&'static str),
    /// Only via `gstn api` for now; the dedicated command arrives in the series.
    Planned(&'static str),
    /// A browser-session-only route (`authorize()` refuses every token):
    /// gstn never covers it; the text says why.
    BrowserOnly(&'static str),
    /// A route for another system's server, never a person's CLI (M3 S2:
    /// kanflow's claim of an act-as assertion, ADR-0025 §9): gstn has no
    /// command; the text says why.
    NotForCli(&'static str),
}

pub const API_ROUTES: &[(&str, &str, Coverage)] = &[
    // Plan 24 (ADR-0044): connecting a PC.
    ("POST", "/api/v1/device-connections", Coverage::Command("setup")),
    ("POST", "/api/v1/device-connections/token", Coverage::Command("setup")),
    (
        "GET",
        "/api/v1/user/device-connections/pending",
        Coverage::BrowserOnly("sessions only: a person approves a PC in the browser (FG-AUTH-0002 session_required); gstn setup shows the page"),
    ),
    (
        "POST",
        "/api/v1/user/device-connections/decide",
        Coverage::BrowserOnly("sessions only: a person approves a PC in the browser (FG-AUTH-0002 session_required); gstn setup shows the page"),
    ),
    (
        "POST",
        "/api/v1/user/device-connections/loopback",
        Coverage::BrowserOnly("sessions only: the consent page's 接続する (FG-AUTH-0002 session_required); gstn setup opens the page"),
    ),
    ("POST", "/api/v1/user/device-token/rotate", Coverage::Command("auth rotate")),
    ("GET", "/api/v1/user/devices", Coverage::Command("device list")),
    ("DELETE", "/api/v1/user/devices/{id}", Coverage::Command("device revoke")),
    // Plan 16 A5 (ADR-0032 Amendment A5): the agent marketplace.
    ("GET", "/api/v1/agent-parts", Coverage::Command("part list")),
    ("GET", "/api/v1/agent-parts/{slug}", Coverage::Command("part view")),
    (
        "GET",
        "/api/v1/agent-parts/{slug}/versions/{version}",
        Coverage::Command("part view"),
    ),
    (
        "POST",
        "/api/v1/agent-parts/{slug}/versions",
        Coverage::BrowserOnly("sessions only: a person publishes in the browser (FG-AUTH-0002 session_required); gstn part publish names the page"),
    ),
    (
        "POST",
        "/api/v1/agent-parts/{slug}/versions/{version}/promote",
        Coverage::BrowserOnly("sessions only: a person promotes in the browser (FG-AUTH-0002 session_required); gstn part promote names the page"),
    ),
    (
        "POST",
        "/api/v1/agent-parts/{slug}/versions/{version}/revoke",
        Coverage::BrowserOnly("sessions only: a person revokes in the browser (FG-AUTH-0002 session_required); gstn part revoke names the page"),
    ),
    // Plan 16 §10.1 B4: community parts (@<user>/<name>).
    (
        "GET",
        "/api/v1/community-parts/{user}/{name}",
        Coverage::Command("part view"),
    ),
    (
        "GET",
        "/api/v1/community-parts/{user}/{name}/versions/{version}",
        Coverage::Command("part view"),
    ),
    (
        "POST",
        "/api/v1/community-parts/{user}/{name}/versions",
        Coverage::BrowserOnly("sessions only: the owner publishes in the browser (FG-AUTH-0002 session_required); gstn part publish --community names the form"),
    ),
    (
        "POST",
        "/api/v1/community-parts/{user}/{name}/versions/{version}/revoke",
        Coverage::BrowserOnly("sessions only: the owner or an administrator revokes in the browser (FG-AUTH-0002 session_required)"),
    ),
    // Plan 16 §11.2 P1: browser part authoring.
    (
        "POST",
        "/api/v1/community-parts/drafts/check",
        Coverage::NotForCli("the authoring screen's live check; gstn part check runs the same publish checks on a part directory locally"),
    ),
    (
        "POST",
        "/api/v1/community-parts/{user}/{name}/author",
        Coverage::BrowserOnly("sessions only: the namespace's owner writes and publishes a part in the browser (FG-AUTH-0002 session_required)"),
    ),
    ("GET", "/api/v1/agent-keys", Coverage::Command("agent keys")),
    // Plan 16 A7 (ADR-0032 Amendment A7): the agent builder.
    (
        "GET",
        "/api/v1/projects/{id}/agent-builder",
        Coverage::Command("agent status"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/agent-builder/recommend",
        Coverage::Command("agent recommend"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/agent-builder/preview",
        Coverage::Command("agent preview"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/agent-builder/compile",
        Coverage::Command("agent apply"),
    ),
    // Plan 16 A9 (ADR-0032 Amendment A9): the update merge requests.
    (
        "GET",
        "/api/v1/projects/{id}/agent-builder/updates",
        Coverage::Command("agent update"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/agent-builder/update",
        Coverage::Command("agent update"),
    ),
    // Plan 16 §11.3 P2: the builder without a project and a person's models.
    (
        "POST",
        "/api/v1/agent-builder/preview",
        Coverage::NotForCli("the builder screen's Dry-Run (plan 16 §11.4 P3); gstn agent export builds and verifies the same source"),
    ),
    (
        "POST",
        "/api/v1/agent-builder/export.zip",
        Coverage::Command("agent export"),
    ),
    (
        "GET",
        "/api/v1/user/agent-models",
        Coverage::NotForCli("the models screen lists them (plan 16 §11.4 P3); gstn names one model by its id"),
    ),
    (
        "POST",
        "/api/v1/user/agent-models",
        Coverage::BrowserOnly("sessions only: a person saves a model in the builder (FG-AUTH-0002 session_required)"),
    ),
    (
        "GET",
        "/api/v1/user/agent-models/{id}",
        Coverage::Command("agent install"),
    ),
    (
        "GET",
        "/api/v1/user/agent-models/{id}/versions",
        Coverage::NotForCli("the models screen's version list (plan 16 §11.4 P3); gstn names a version as ID@VERSION"),
    ),
    (
        "POST",
        "/api/v1/user/agent-models/{id}/versions",
        Coverage::BrowserOnly("sessions only: a person saves the next version in the builder (FG-AUTH-0002 session_required)"),
    ),
    (
        "GET",
        "/api/v1/user/agent-models/{id}/versions/{version}",
        Coverage::NotForCli("the builder screen reopens a saved version (plan 16 §11.4 P3); gstn agent export downloads it"),
    ),
    (
        "GET",
        "/api/v1/user/agent-models/{id}/versions/{version}/export.zip",
        Coverage::Command("agent install"),
    ),
    (
        "POST",
        "/api/v1/user/agent-models/{id}/archive",
        Coverage::BrowserOnly("sessions only: a person archives a model in the browser (FG-AUTH-0002 session_required)"),
    ),
    (
        "POST",
        "/api/v1/user/agent-models/{id}/versions/{version}/apply",
        Coverage::NotForCli("the models screen applies a saved version as the builder's merge request (plan 16 §11.4 P3); gstn agent apply builds an exact selection"),
    ),
    // Plan 16 §11.5 P4: the instance's community-part policy and the
    // merge request's "unreviewed parts" band.
    (
        "GET",
        "/api/v1/agent-community-policy",
        Coverage::NotForCli("the administration screen's switch and its confirmation read it (plan 16 §11.5 P4); gstn meets the policy as FG-AGENT-0026, and forge doctor agent.community_policy shows it"),
    ),
    (
        "PUT",
        "/api/v1/admin/agent-community-policy",
        Coverage::BrowserOnly("an administrator's web session only: a token never changes the community-part policy (FG-AUTH-0002 session_required)"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/agent-lock",
        Coverage::NotForCli("the merge request screen's unreviewed-parts band (plan 16 §11.5 P4); gstn agent verify reads the lock itself"),
    ),
    ("GET", "/api/v1/user", Coverage::Command("auth status")),
    // The gstn distribution: the browser download and the desktop setup
    // tool fetch it; `gstn self-update` is reserved, not implemented.
    (
        "GET",
        "/api/v1/clients",
        Coverage::NotForCli("the gstn binaries themselves, for the browser download and the desktop setup tool (gstn self-update is reserved, not built)"),
    ),
    (
        "GET",
        "/api/v1/clients/gstn/{target}/binary",
        Coverage::NotForCli("the gstn binaries themselves, for the browser download and the desktop setup tool (gstn self-update is reserved, not built)"),
    ),
    // M2 MR6: tokens, sessions, users.
    ("GET", "/api/v1/user/tokens", Coverage::Command("token list")),
    (
        "POST",
        "/api/v1/user/tokens",
        Coverage::BrowserOnly("sessions only: a token never creates a token (FG-AUTH-0002 session_required); create one in the browser"),
    ),
    (
        "DELETE",
        "/api/v1/user/tokens/{id}",
        Coverage::Command("token revoke"),
    ),
    // M4 C13: your SSH keys (ADR-0033 §2).
    (
        "GET",
        "/api/v1/user/ssh-keys",
        Coverage::Command("ssh-key list"),
    ),
    (
        "POST",
        "/api/v1/user/ssh-keys",
        Coverage::BrowserOnly("sessions only: a token never adds an SSH key (FG-AUTH-0002 session_required); add it in the browser"),
    ),
    (
        "DELETE",
        "/api/v1/user/ssh-keys/{id}",
        Coverage::Command("ssh-key delete"),
    ),
    // M3 N1: your own notification settings.
    (
        "GET",
        "/api/v1/user/notification-preferences",
        Coverage::Command("notifications get"),
    ),
    (
        "PUT",
        "/api/v1/user/notification-preferences",
        Coverage::Command("notifications set"),
    ),
    // M3 U4: your in-app notifications.
    (
        "GET",
        "/api/v1/user/notifications",
        Coverage::Command("notifications list"),
    ),
    (
        "GET",
        "/api/v1/user/notifications/unread-count",
        Coverage::Command("notifications count"),
    ),
    (
        "POST",
        "/api/v1/user/notifications/{id}/read",
        Coverage::Command("notifications read"),
    ),
    (
        "POST",
        "/api/v1/user/notifications/read-all",
        Coverage::Command("notifications read"),
    ),
    (
        "GET",
        "/api/v1/user/sessions",
        Coverage::BrowserOnly("your web sessions; tokens are refused (ADR-0021 §17)"),
    ),
    (
        "DELETE",
        "/api/v1/user/sessions/{public_id}",
        Coverage::BrowserOnly("ending one of your web sessions; tokens are refused (ADR-0021 §17)"),
    ),
    // plan 15 MR 6 / MR 8: your own work across projects.
    (
        "GET",
        "/api/v1/user/merge-requests",
        Coverage::Command("mr mine"),
    ),
    (
        "GET",
        "/api/v1/user/merge-requests/counts",
        Coverage::Command("mr mine"),
    ),
    ("GET", "/api/v1/user/activity", Coverage::Command("activity")),
    ("GET", "/api/v1/users", Coverage::Command("user search")),
    // M3 S0: service accounts.
    (
        "GET",
        "/api/v1/admin/service-accounts",
        Coverage::Command("admin service-account list"),
    ),
    (
        "POST",
        "/api/v1/admin/service-accounts",
        Coverage::BrowserOnly("an administrator's web session only: a token never creates a service account (FG-AUTH-0002 session_required)"),
    ),
    (
        "GET",
        "/api/v1/admin/service-accounts/{id}",
        Coverage::Command("admin service-account view"),
    ),
    (
        "PATCH",
        "/api/v1/admin/service-accounts/{id}",
        Coverage::Command("admin service-account update"),
    ),
    (
        "GET",
        "/api/v1/admin/service-accounts/{id}/tokens",
        Coverage::Command("admin service-account tokens"),
    ),
    (
        "POST",
        "/api/v1/admin/service-accounts/{id}/tokens",
        Coverage::BrowserOnly("an administrator's web session only: a token never issues a token (FG-AUTH-0002 session_required)"),
    ),
    (
        "DELETE",
        "/api/v1/admin/service-accounts/{id}/tokens/{token_id}",
        Coverage::Command("admin service-account revoke-token"),
    ),
    // M3 C1: the check namespaces of a service account.
    (
        "GET",
        "/api/v1/admin/service-accounts/{id}/check-grants",
        Coverage::Command("admin service-account check-grants"),
    ),
    (
        "PUT",
        "/api/v1/admin/service-accounts/{id}/check-grants/{project_id}/{namespace}",
        Coverage::Command("admin service-account grant-checks"),
    ),
    (
        "DELETE",
        "/api/v1/admin/service-accounts/{id}/check-grants/{project_id}/{namespace}",
        Coverage::Command("admin service-account revoke-checks"),
    ),
    // M3 I1a: integrations and project bindings.
    (
        "GET",
        "/api/v1/admin/integrations",
        Coverage::Command("admin integration list"),
    ),
    (
        "POST",
        "/api/v1/admin/integrations",
        Coverage::BrowserOnly("an administrator's web session only: a token never creates an integration (FG-AUTH-0002 session_required)"),
    ),
    (
        "GET",
        "/api/v1/admin/integrations/{id}",
        Coverage::Command("admin integration view"),
    ),
    (
        "PATCH",
        "/api/v1/admin/integrations/{id}",
        Coverage::BrowserOnly("an administrator's web session only: a token never changes an integration (FG-AUTH-0002 session_required); to stop one with a token, disable its service account (user disable)"),
    ),
    (
        "GET",
        "/api/v1/admin/integrations/{id}/bindings",
        Coverage::Command("admin integration bindings"),
    ),
    // M3 I1c: the event feed (the integration's own service account).
    (
        "GET",
        "/api/v1/integrations/{id}/events",
        Coverage::Command("integration events"),
    ),
    (
        "GET",
        "/api/v1/integrations/{id}/events/cursor",
        Coverage::Command("integration cursor"),
    ),
    // M3 I1d: the development status (the integration's own service account).
    (
        "GET",
        "/api/v1/integrations/{id}/dev-status",
        Coverage::Command("integration dev-status-list"),
    ),
    (
        "GET",
        "/api/v1/integrations/{id}/work-items/{ref}/dev-status",
        Coverage::Command("integration dev-status"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/integration-bindings",
        Coverage::Command("integration-binding list"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/integration-bindings/{integration_id}",
        Coverage::Command("integration-binding set"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/integration-bindings/{integration_id}",
        Coverage::Command("integration-binding remove"),
    ),
    ("GET", "/api/v1/admin/users", Coverage::Command("user list")),
    (
        "POST",
        "/api/v1/admin/users/{id}/disable",
        Coverage::Command("user disable"),
    ),
    (
        "GET",
        "/api/v1/admin/users/{id}/sessions",
        Coverage::Command("user sessions"),
    ),
    // ADR-0021 amendment 2026-11-20: the org claims' snapshot.
    (
        "GET",
        "/api/v1/admin/users/{id}/org-profile",
        Coverage::Command("user org-profile"),
    ),
    (
        "GET",
        "/api/v1/user/org-profile",
        Coverage::Command("user org-profile"),
    ),
    (
        "DELETE",
        "/api/v1/admin/users/{id}/sessions",
        Coverage::Command("user end-sessions"),
    ),
    (
        "GET",
        "/api/v1/session",
        Coverage::BrowserOnly("the web session and its CSRF token; tokens are refused (ADR-0021)"),
    ),
    ("GET", "/api/v1/groups", Coverage::Command("group list")),
    ("POST", "/api/v1/groups", Coverage::Command("group create")),
    (
        "GET",
        "/api/v1/groups/{id}",
        Coverage::Command("group view"),
    ),
    (
        "PATCH",
        "/api/v1/groups/{id}",
        Coverage::Command("group edit"),
    ),
    (
        "GET",
        "/api/v1/groups/{id}/members",
        Coverage::Command("member list"),
    ),
    (
        "POST",
        "/api/v1/groups/{id}/members",
        Coverage::Command("member add"),
    ),
    (
        "PATCH",
        "/api/v1/groups/{id}/members/{user_id}",
        Coverage::Command("member set-role"),
    ),
    (
        "DELETE",
        "/api/v1/groups/{id}/members/{user_id}",
        Coverage::Command("member remove"),
    ),
    (
        "POST",
        "/api/v1/groups/{id}/subgroups",
        Coverage::Command("group create"),
    ),
    // Plan 15 MR 3: who may see a group is decided in a session.
    (
        "PATCH",
        "/api/v1/groups/{id}/visibility",
        Coverage::BrowserOnly("sessions only: a token never changes a group's visibility (FG-AUTH-0002 session_required); change it in the browser"),
    ),
    (
        "POST",
        "/api/v1/groups/{id}/transfer",
        Coverage::Command("group move"),
    ),
    (
        "GET",
        "/api/v1/namespaces/resolve",
        Coverage::Command("namespace resolve"),
    ),
    (
        "POST",
        "/api/v1/namespaces/tombstones/release",
        Coverage::Command("namespace release-path"),
    ),
    ("GET", "/api/v1/projects", Coverage::Command("project list")),
    (
        "POST",
        "/api/v1/projects",
        Coverage::Command("project create"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}",
        Coverage::Command("project view"),
    ),
    (
        "PATCH",
        "/api/v1/projects/{id}",
        Coverage::Command("project edit"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}",
        Coverage::Command("project delete"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/restore",
        Coverage::Command("project restore"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/transfer",
        Coverage::Command("project move"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/members",
        Coverage::Command("member list"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/members",
        Coverage::Command("member add"),
    ),
    (
        "PATCH",
        "/api/v1/projects/{id}/members/{user_id}",
        Coverage::Command("member set-role"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/members/{user_id}",
        Coverage::Command("member remove"),
    ),
    // ADR-0038 §2: org bindings (changing them is a web session's).
    (
        "GET",
        "/api/v1/projects/{id}/org-bindings",
        Coverage::Command("member org-bindings"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/org-bindings",
        Coverage::BrowserOnly("sessions only: a token never adds an org binding (FG-AUTH-0002 session_required); add it in the project's members settings"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/org-bindings/{binding_id}",
        Coverage::BrowserOnly("sessions only: a token never removes an org binding (FG-AUTH-0002 session_required); remove it in the project's members settings"),
    ),
    (
        "GET",
        "/api/v1/groups/{id}/org-bindings",
        Coverage::Command("member org-bindings"),
    ),
    (
        "POST",
        "/api/v1/groups/{id}/org-bindings",
        Coverage::BrowserOnly("sessions only: a token never adds an org binding (FG-AUTH-0002 session_required); add it in the group's members settings"),
    ),
    (
        "DELETE",
        "/api/v1/groups/{id}/org-bindings/{binding_id}",
        Coverage::BrowserOnly("sessions only: a token never removes an org binding (FG-AUTH-0002 session_required); remove it in the group's members settings"),
    ),
    (
        "GET",
        "/api/v1/org-units",
        Coverage::Command("member org-units"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/repository/refs",
        Coverage::Command("browse refs"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/repository/resolve",
        Coverage::Command("browse resolve"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/repository/tree",
        Coverage::Command("browse tree"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/repository/blob",
        Coverage::Command("browse file"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/repository/commits",
        Coverage::Command("browse commits"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/repository/commits/{oid}",
        Coverage::Command("browse commit"),
    ),
    // Simple editor E1: one file committed like a push.
    (
        "POST",
        "/api/v1/projects/{id}/repository/commits/single-file",
        Coverage::Command("browse commit-file"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/repository/compare",
        Coverage::Command("browse compare"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/repository/blame",
        Coverage::Command("browse blame"),
    ),
    // M3 X1: `.forge/repo.yml` and its spec references.
    (
        "GET",
        "/api/v1/projects/{id}/repository/spec-refs",
        Coverage::Command("browse spec-refs"),
    ),
    // M3 X4: the spec API (plan 03 §7.2).
    (
        "GET",
        "/api/v1/projects/{id}/specs/requirements",
        Coverage::Command("spec requirements"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/specs/versions",
        Coverage::Command("spec versions"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/specs/diff",
        Coverage::Command("spec diff"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/specs/trace",
        Coverage::Command("spec trace"),
    ),
    // M3 X5: the context API (plan 03 §6).
    (
        "GET",
        "/api/v1/projects/{id}/context/work-item",
        Coverage::Command("context work-item"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/context/requirement",
        Coverage::Command("context requirement"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/context",
        Coverage::Command("context merge-request"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/protected-refs",
        Coverage::Command("protected-ref list"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/protected-refs",
        Coverage::Command("protected-ref add"),
    ),
    (
        "PATCH",
        "/api/v1/projects/{id}/protected-refs/{rule_id}",
        Coverage::Command("protected-ref edit"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/protected-refs/{rule_id}",
        Coverage::Command("protected-ref remove"),
    ),
    // M3 R1a: merge requests.
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests",
        Coverage::Command("mr list"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests",
        Coverage::Command("mr create"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}",
        Coverage::Command("mr view"),
    ),
    (
        "PATCH",
        "/api/v1/projects/{id}/merge-requests/{iid}",
        Coverage::Command("mr edit"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/close",
        Coverage::Command("mr close"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/reopen",
        Coverage::Command("mr reopen"),
    ),
    // M3 R2 (ADR-0024 §1–§3): versions, their diffs and the mergeability.
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/versions",
        Coverage::Command("mr versions"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/versions/{version}/diff",
        Coverage::Command("mr diff"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/compare",
        Coverage::Command("mr diff"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/mergeability",
        Coverage::Command("mr mergeability"),
    ),
    // M3 X6 (plan 04 C-2): predicted conflicts between open merge requests.
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/conflicts",
        Coverage::Command("conflicts"),
    ),
    // M3 R3 (ADR-0024 §6, §12): discussions.
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/discussions",
        Coverage::Command("mr discussions"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/discussions",
        Coverage::Command("mr comment"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/discussions/{discussion_id}/notes",
        Coverage::Command("mr comment"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/discussions/{discussion_id}/resolve",
        Coverage::Command("mr resolve"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/discussions/{discussion_id}/unresolve",
        Coverage::Command("mr resolve"),
    ),
    // M3 R4 (ADR-0024 §4): merging.
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/merge",
        Coverage::Command("mr merge"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/merge",
        Coverage::Command("mr merge-status"),
    ),
    // M4 C10: one-step revert.
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/revert",
        Coverage::Command("mr revert"),
    ),
    // M3 R5 (ADR-0024 §8): approvals and approval rules.
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/approve",
        Coverage::Command("mr approve"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/unapprove",
        Coverage::Command("mr unapprove"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/approvals",
        Coverage::Command("mr approvals"),
    ),
    // M3 I1b (plan 02 §2): a merge request's work item links.
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/work-items",
        Coverage::Command("mr work-items"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/merge-requests/{iid}/work-items/{ref}",
        Coverage::Command("mr link-work-item"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/merge-requests/{iid}/work-items/{ref}",
        Coverage::Command("mr unlink-work-item"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/approval-rules",
        Coverage::Command("approval-rule list"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/approval-rules/{name}",
        Coverage::Command("approval-rule set"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/approval-rules/{name}",
        Coverage::Command("approval-rule remove"),
    ),
    // M3 R6 (ADR-0024 §7, §4.1, §9, §12): the merge status, settings, the
    // CODEOWNERS switch and the protected branch merge rules.
    // M5 L5-5: the AI first pass.
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/ai-review",
        Coverage::Command("mr ai-review"),
    ),
    // Plan 23: the content translations of a merge request (the screen's).
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/translations",
        Coverage::NotForCli("the merge request screen's machine translation for a person's display language (plan 23); an agent reads the source text with mr show, never a translation"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/translations/requests",
        Coverage::NotForCli("a person's screen asks for a translation when it opens a merge request (people only; agent tokens are refused)"),
    ),
    // Plan 22 stage 1: the auto-merge AI risk record (shadow).
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/ai-risk",
        Coverage::NotForCli("the merge request screen's shadow record of the auto-merge AI risk layer (plan 22 stage 1: measured, not acted on); an agent reads auto-merge's own decision with auto-merge mr, which is what merges"),
    ),
    // Plan 17 P17-10: the AI asset draft on the merge request screen.
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/ai-draft",
        Coverage::NotForCli("the merge request screen's notice of the AI asset draft (a person decides whether to apply it); an agent reads the ai-draft/<id> branch and its commit with the repository commands"),
    ),
    // M5 L5-6: a person's verdict on a finding (the merge request screen).
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/ai-review/feedback",
        Coverage::NotForCli("a person's 役に立った / 誤り on a finding, from the merge request screen: agents never vote (plan 19 §4) and gstn is the agents' tool"),
    ),
    // Plan 19 §8.2: asking the first pass again (a person's token).
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/ai-review/rerun",
        Coverage::Command("mr ai-review-rerun"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/status",
        Coverage::Command("mr status"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/merge-settings",
        Coverage::Command("merge-settings show"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/merge-settings",
        Coverage::Command("merge-settings set"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/merge-settings/codeowners-enforcement",
        Coverage::Command("codeowners-enforcement suspend"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/protected-refs/{rule_id}/merge-rule",
        Coverage::Command("merge-rule set"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/protected-refs/{rule_id}/merge-rule",
        Coverage::Command("merge-rule remove"),
    ),
    // M3 C1 (ADR-0024 §10): the Checks API.
    (
        "POST",
        "/api/v1/projects/{id}/commits/{sha}/checks",
        Coverage::Command("checks report"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/commits/{sha}/checks",
        Coverage::Command("checks list"),
    ),
    // M3 I2 (ADR-0016 §8): project webhooks.
    (
        "GET",
        "/api/v1/projects/{id}/webhooks",
        Coverage::Command("webhook list"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/webhooks",
        Coverage::Command("webhook create"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/webhooks/event-types",
        Coverage::Command("webhook event-types"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/webhooks/{webhook_id}",
        Coverage::Command("webhook view"),
    ),
    (
        "PATCH",
        "/api/v1/projects/{id}/webhooks/{webhook_id}",
        Coverage::Command("webhook update"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/webhooks/{webhook_id}",
        Coverage::Command("webhook delete"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/webhooks/{webhook_id}/secret",
        Coverage::Command("webhook rotate-secret"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/webhooks/{webhook_id}/deliveries",
        Coverage::Command("webhook deliveries"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/webhooks/{webhook_id}/deliveries/{delivery_id}/redeliver",
        Coverage::Command("webhook redeliver"),
    ),
    // Plan 13 stage 3: the document API.
    (
        "GET",
        "/api/v1/projects/{id}/documents",
        Coverage::Command("doc list"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/documents/{doc_id}",
        Coverage::Command("doc show"),
    ),
    // Plan 13 §8.2: who refers to a document, and one block alone.
    (
        "GET",
        "/api/v1/projects/{id}/documents/{doc_id}/referenced-by",
        Coverage::Command("doc refs"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/documents/{doc_id}/blocks/{block_id}",
        Coverage::Command("doc show"),
    ),
    // Plan 13 stage 4 part A: document revisions and edit claims.
    (
        "GET",
        "/api/v1/projects/{id}/documents/{doc_id}/status",
        Coverage::Command("doc status"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/documents/{doc_id}/versions",
        Coverage::Command("doc versions"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/documents/{doc_id}/edit-claim",
        Coverage::Command("doc claim"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/documents/{doc_id}/edit-claim",
        Coverage::Command("doc release"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/documents/{doc_id}/edit-claim/revoke",
        Coverage::Command("doc release"),
    ),
    // Plan 13 Q13 (ADR-0026): the document lint migration setting.
    (
        "GET",
        "/api/v1/projects/{id}/doc-lint/migration",
        Coverage::Command("doc migration show"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/doc-lint/migration",
        Coverage::Command("doc migration set"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/doc-lint/migration",
        Coverage::Command("doc migration clear"),
    ),
    // M3 O2 (ADR-0024 Amendment O2): the push mirror to GitLab.
    (
        "GET",
        "/api/v1/projects/{id}/push-mirror",
        Coverage::Command("mirror show"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/push-mirror",
        Coverage::Command("mirror set"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/push-mirror",
        Coverage::Command("mirror remove"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/push-mirror/sync",
        Coverage::Command("mirror sync"),
    ),
    // M4 C2 (plan 14): CI pipelines.
    (
        "GET",
        "/api/v1/projects/{id}/pipelines",
        Coverage::Command("pipeline list"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/pipelines",
        Coverage::Command("pipeline run"),
    ),
    // Plan 18 S5: run the merge request pipeline on the current target.
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/pipeline",
        Coverage::Command("mr run-pipeline"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/pipelines/{pipeline_id}",
        Coverage::Command("pipeline show"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/pipelines/{pipeline_id}/cancel",
        Coverage::Command("pipeline cancel"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/pipelines/{pipeline_id}/retry",
        Coverage::Command("pipeline retry"),
    ),
    // M4 C12 (plan 14): a manual job's start and the pipeline schedules.
    (
        "POST",
        "/api/v1/projects/{id}/pipelines/{pipeline_id}/jobs/{job_id}/play",
        Coverage::Command("pipeline play"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/pipeline-schedules",
        Coverage::Command("pipeline schedule list"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/pipeline-schedules",
        Coverage::Command("pipeline schedule create"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/pipeline-schedules/{schedule_id}",
        Coverage::Command("pipeline schedule update"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/pipeline-schedules/{schedule_id}",
        Coverage::Command("pipeline schedule delete"),
    ),
    // M4 C5 (plan 14): CI outputs, decided on their marks.
    (
        "GET",
        "/api/v1/projects/{id}/pipelines/{pipeline_id}/jobs/{job_id}/log",
        Coverage::Command("pipeline log"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/pipelines/{pipeline_id}/diagnosis",
        Coverage::Command("pipeline diagnosis"),
    ),
    // M4 C8 (ADR-0030): the merge queue.
    (
        "GET",
        "/api/v1/projects/{id}/merge-queue",
        Coverage::Command("queue list"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/merge-queue/pause",
        Coverage::Command("queue pause"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/merge-queue/resume",
        Coverage::Command("queue resume"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/merge-queue",
        Coverage::Command("queue add"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/merge-requests/{iid}/merge-queue",
        Coverage::Command("queue remove"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/merge-queue",
        Coverage::Command("queue status"),
    ),
    // M4 C9 (ADR-0017 Amendment 2026-11-13): auto-merge.
    (
        "GET",
        "/api/v1/projects/{id}/auto-merge",
        Coverage::Command("auto-merge status"),
    ),
    // Plan 19 §8.2: a project's llm.review and the gateway's pause.
    (
        "GET",
        "/api/v1/projects/{id}/llm",
        Coverage::Command("llm review"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/llm",
        Coverage::BrowserOnly("sessions only: a Maintainer sets llm.review in the browser (FG-AUTH-0002 session_required for a token)"),
    ),
    (
        "POST",
        "/api/v1/admin/llm/pause",
        Coverage::Command("llm pause"),
    ),
    (
        "POST",
        "/api/v1/admin/llm/resume",
        Coverage::Command("llm resume"),
    ),
    // Plan 17 P17-3 (ADR-0035): a project's ai_assets.enabled.
    (
        "GET",
        "/api/v1/projects/{id}/ai-assets",
        Coverage::Command("ai-asset status"),
    ),
    // Plan 17 P17-7: pfs-ai-bundle releases.
    (
        "GET",
        "/api/v1/projects/{id}/ai-asset-releases",
        Coverage::Command("ai-asset releases"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/ai-asset-releases",
        Coverage::Command("ai-asset release"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/ai-asset-releases/{version}",
        Coverage::Command("ai-asset releases"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/ai-asset-releases/{version}/deployments",
        Coverage::Command("ai-asset release-deploy"),
    ),
    // Plan 17 P17-7b: the withdrawal of a bad release.
    (
        "POST",
        "/api/v1/projects/{id}/ai-asset-releases/{version}/withdrawal",
        Coverage::Command("ai-asset release-withdraw"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/ai-asset-rollbacks",
        Coverage::Command("ai-asset rollback"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/ai-assets",
        Coverage::BrowserOnly("sessions only: a Maintainer turns ai_assets.enabled on or off in the browser (FG-AUTH-0002 session_required for a token)"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/auto-merge",
        Coverage::BrowserOnly("sessions only: the Owner changes merge.auto in the browser (FG-AUTH-0002 session_required for a token)"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/auto-merge/stop",
        Coverage::Command("auto-merge stop"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/auto-merge/resume",
        Coverage::Command("auto-merge resume"),
    ),
    (
        "POST",
        "/api/v1/admin/auto-merge/stop",
        Coverage::Command("auto-merge instance-stop"),
    ),
    (
        "POST",
        "/api/v1/admin/auto-merge/resume",
        Coverage::Command("auto-merge instance-resume"),
    ),
    // M4 close: the instance's merge.allow_full_auto.
    (
        "PUT",
        "/api/v1/admin/auto-merge/allow-full-auto",
        Coverage::BrowserOnly("sessions only: an administrator allows full auto-merge in the browser (FG-AUTH-0002 session_required for a token); runbook auto-merge"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/auto-merge",
        Coverage::Command("auto-merge mr"),
    ),
    // M4 C14 (ADR-0017 Amendment C14): the deterministic autofix.
    (
        "GET",
        "/api/v1/projects/{id}/autofix",
        Coverage::Command("autofix status"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/autofix",
        Coverage::Command("autofix enable"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/autofix",
        Coverage::Command("autofix mr"),
    ),
    // M4 C6 (ADR-0029 decision 8): a project's CI variables.
    (
        "GET",
        "/api/v1/projects/{id}/ci/variables",
        Coverage::Command("ci variable list"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/ci/variables/{name}",
        Coverage::Command("ci variable set"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/ci/variables/{name}",
        Coverage::Command("ci variable delete"),
    ),
    // M4 C6: CI artifacts, decided on their marks like the log.
    (
        "GET",
        "/api/v1/projects/{id}/pipelines/{pipeline_id}/jobs/{job_id}/artifacts",
        Coverage::Command("pipeline artifacts"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/pipelines/{pipeline_id}/jobs/{job_id}/artifacts/{artifact_id}",
        Coverage::Command("pipeline artifact-download"),
    ),
    (
        "PUT",
        "/api/v1/runner/jobs/{job_id}/artifacts",
        Coverage::NotForCli("a job's artifact upload: forge-runner with the job's own token (M4 C6); a person's token is refused (job_only)"),
    ),
    (
        "GET",
        "/api/v1/runner/jobs/{job_id}/needs/artifacts",
        Coverage::NotForCli("a job's needs: forge-runner with the job's own token (M4 C6)"),
    ),
    (
        "GET",
        "/api/v1/runner/jobs/{job_id}/needs/artifacts/{artifact_id}",
        Coverage::NotForCli("a job's needs: forge-runner with the job's own token (M4 C6)"),
    ),
    // M4 C3 (plan 14, ADR-0029): runners. The administration is an
    // administrator's web session; the runner API takes a runner's token
    // (forge-runner, C4), never a person's.
    (
        "GET",
        "/api/v1/admin/runners",
        Coverage::BrowserOnly("an administrator's web session only: tokens are refused (FG-AUTH-0002 session_required); runbook ci-runner"),
    ),
    (
        "POST",
        "/api/v1/admin/runners",
        Coverage::BrowserOnly("registering a runner shows its token once: an administrator's web session only (FG-AUTH-0002 session_required); runbook ci-runner"),
    ),
    (
        "PATCH",
        "/api/v1/admin/runners/{runner_id}",
        Coverage::BrowserOnly("enabling or disabling a runner: an administrator's web session only (FG-AUTH-0002 session_required); runbook ci-runner"),
    ),
    (
        "POST",
        "/api/v1/runner/jobs/request",
        Coverage::NotForCli("the runner API: forge-runner (M4 C4) with a runner's token; a person's token is refused (runner_only)"),
    ),
    (
        "POST",
        "/api/v1/runner/jobs/{job_id}/heartbeat",
        Coverage::NotForCli("the runner API: forge-runner (M4 C4) extends the lease of a job it holds"),
    ),
    (
        "POST",
        "/api/v1/runner/jobs/{job_id}/log",
        Coverage::NotForCli("the runner API: forge-runner (M4 C4) appends the job's log; logs are read in C5"),
    ),
    (
        "POST",
        "/api/v1/runner/jobs/{job_id}/complete",
        Coverage::NotForCli("the runner API: forge-runner (M4 C4) reports the job's result"),
    ),
    // M4 C4 (ADR-0029 §3): the job's fetch of its pinned commit, git's
    // Smart HTTP with the job's token only.
    (
        "GET",
        "/api/v1/runner/jobs/{job_id}/repo.git/info/refs",
        Coverage::NotForCli("Smart HTTP for a CI job: forge-runner's git fetches the pipeline's pinned commit with the job's token fgj_...; a person's token is refused"),
    ),
    (
        "POST",
        "/api/v1/runner/jobs/{job_id}/repo.git/git-upload-pack",
        Coverage::NotForCli("Smart HTTP for a CI job: upload-pack of the pinned commit (forge-runner's git, the job's token only)"),
    ),
    // M3 R1b (ADR-0024 §2): `SessionOnly` — every token, `admin` scope
    // included, is refused; gstn holds a token.
    (
        "POST",
        "/api/v1/projects/{id}/merge-requests/{iid}/version-refs/purge",
        Coverage::BrowserOnly("secret removal: a human administrator's web session only; tokens are refused (FG-AUTH-0002 session_required); runbook secret-removal"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/visibility",
        Coverage::Command("project visibility"),
    ),
    // M3 S2 (ADR-0025 §5): acting for a person.
    (
        "GET",
        "/api/v1/projects/{id}/merge-requests/{iid}/act-as-confirmation",
        Coverage::BrowserOnly("the act-as confirmation screen: a person's web session only; tokens are refused (FG-AUTH-0002 session_required)"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/integration-bindings/act-as-confirmation",
        Coverage::BrowserOnly("the binding confirmation screen (M3 X3): a person's web session only; tokens are refused (FG-AUTH-0002 session_required)"),
    ),
    (
        "POST",
        "/api/v1/integrations/{id}/act-as/claim",
        Coverage::NotForCli("kanflow's server claims the assertion a person confirmed (an integration's act_as token); gstn never acts for a person"),
    ),
    // M3 X3: a kanflow project's repositories (plan 03 §7.1).
    (
        "GET",
        "/api/v1/repositories",
        Coverage::NotForCli("kanflow's registration screen searches the repositories a PO / SM may bind, acting for them; in gstn a person names a project by its path"),
    ),
    (
        "GET",
        "/api/v1/integrations/{id}/bindings",
        Coverage::NotForCli("kanflow's server lists its kanflow projects' repositories (the integration's own service account); a person reads a project's bindings with integration-binding list"),
    ),
    (
        "POST",
        "/api/v1/integrations/{id}/bindings",
        Coverage::NotForCli("kanflow's server binds a repository for the PO / SM who confirmed it (act_as + binding_set assertion); a person binds with integration-binding set"),
    ),
    (
        "PATCH",
        "/api/v1/integrations/{id}/bindings/{binding_id}",
        Coverage::NotForCli("kanflow's server changes a binding's setting for the person who confirmed it (act_as + binding_set assertion)"),
    ),
    (
        "DELETE",
        "/api/v1/integrations/{id}/bindings/{binding_id}",
        Coverage::NotForCli("kanflow's server removes a binding for the person who confirmed it (act_as + binding_remove assertion); a person unbinds with integration-binding remove"),
    ),
    (
        "POST",
        "/api/v1/users/{id}/rename",
        Coverage::Command("user rename"),
    ),
    // M4 C11 (ADR-0031): deployments (prod is approved in the browser).
    (
        "GET",
        "/api/v1/projects/{id}/deploy/environments",
        Coverage::Command("deploy envs"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/deploy/environments/{tier}",
        Coverage::Command("deploy env-set"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/deploy/environments/{tier}/targets/{name}",
        Coverage::Command("deploy target-set"),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/deployments",
        Coverage::Command("deploy list"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/deployments",
        Coverage::Command("deploy request"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/deployments/{deployment_id}/approve",
        Coverage::BrowserOnly("a deployment is approved in a web session only (every tier): tokens are refused (FG-AUTH-0002 session_required); runbook deploy"),
    ),
    // M6: knowledge search (one box over wiki, documents, code and issues).
    (
        "GET",
        "/api/v1/search",
        Coverage::Command("search"),
    ),
    // M5 L5-9: kanflow's AI chat tool pack (each tool is a route covered
    // by its own row).
    (
        "GET",
        "/api/v1/ai-tools",
        Coverage::NotForCli("kanflow's AI chat tool pack, read by kanflow's service account; each tool is an API route gstn already covers"),
    ),
    // M5 L5-7b: a stored incident diagnosis.
    (
        "GET",
        "/api/v1/admin/diagnoses/{advice_id}",
        Coverage::Command("ops diagnosis"),
    ),
    // M5 L5-8: the approval facts and summary.
    (
        "GET",
        "/api/v1/projects/{id}/deployments/{deployment_id}/approval-summary",
        Coverage::Command("deploy summary"),
    ),
    // ADR-0038 §3.4–§3.6 (step C): approvers and delegations.
    (
        "GET",
        "/api/v1/projects/{id}/deploy/approvers",
        Coverage::Command("deploy approvers"),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/deploy/environments/{tier}/approvers",
        Coverage::Command("deploy approvers-set"),
    ),
    (
        "GET",
        "/api/v1/user/approval-delegation",
        Coverage::Command("delegation show"),
    ),
    (
        "PUT",
        "/api/v1/user/approval-delegation",
        Coverage::BrowserOnly("a delegation lets someone approve for you: set in a web session only (FG-AUTH-0002 session_required); 個人設定 → 代理の承認"),
    ),
    (
        "DELETE",
        "/api/v1/user/approval-delegation",
        Coverage::BrowserOnly("removed in a web session only, like setting it (FG-AUTH-0002 session_required)"),
    ),
    // Plan 20 W2: a project's wiki; W4: read the link (the web "Wiki" tab).
    (
        "GET",
        "/api/v1/projects/{id}/wiki",
        Coverage::Command("wiki show"),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/wiki",
        Coverage::Command("wiki create"),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/wiki",
        Coverage::Command("wiki unlink"),
    ),
    // Plan 20 N1: a person's notes.
    ("GET", "/api/v1/user/notes", Coverage::Command("note show")),
    ("POST", "/api/v1/user/notes", Coverage::Command("note create")),
];

/// Commands that call no API route, and why: local work only (C-1 counts
/// them as "local", not as uncovered).
pub const LOCAL_COMMANDS: &[(&str, &str)] = &[
    (
        "install",
        "Windows: copies the running gstn.exe into the user's programs folder, edits the user PATH and config.toml; the optional gstn setup at the end is the setup command's own call",
    ),
    (
        "auth logout",
        "removes the token stored on this computer (never revokes it on the server)",
    ),
    (
        "auth git-credential",
        "the git credential helper: answers git from the stored token, or edits the global git config",
    ),
    (
        "doc fmt",
        "plan 13 stage 2: formats the working tree's documents with forge-doc; nothing is sent",
    ),
    (
        "doc lint",
        "plan 13 stage 2: the forge/doc-lint lint on the working tree with forge-doc; nothing is sent",
    ),
    (
        "ci lint",
        "plan 14 C1: the forge/ci-lint lint on the working tree's .forge-ci.yml with forge-ci; nothing is sent",
    ),
    (
        "ci plan",
        "plan 14 C1: the execution plan of the working tree's .forge-ci.yml with forge-ci; nothing is sent",
    ),
    (
        "ai-asset lint",
        "plan 17 P17-3: the AI asset lint on the working tree with forge-doc; nothing is sent",
    ),
    (
        "edge release verify",
        "plan 21 E1: checks a signed edge release file (manifest, digest, Ed25519 signature) and optionally its blobs with forge-edge and local keys; nothing is sent",
    ),
    (
        "agent verify",
        "plan 16 A1: checks the working tree's agent configuration against agent.lock.json and the part signatures with forge-agent and local keys; nothing is sent",
    ),
    (
        "part check",
        "ADR-0032 Amendment 2026-12-07: the publish checks (part.toml, scan, the tier's rules, community destructive instructions) on a part directory with forge-agent; nothing is sent",
    ),
    (
        "part promote",
        "plan 16 A5: promoting is a web session's (a token is refused); prints the page, nothing is sent",
    ),
    (
        "part revoke",
        "plan 16 A5: revoking is a web session's (a token is refused); prints the page, nothing is sent",
    ),
    (
        "part import",
        "plan 16 A6: converts part.json or .claude/ trees into part.toml directories with forge-agent's lint and scan; nothing is sent",
    ),
    ("help", "describes the commands from the registry"),
    ("schema", "describes one command from the registry"),
];

/// Routes outside `/api/v1` and how they are covered.
pub fn non_api_coverage(path: &str) -> &'static str {
    if path == "/healthz" || path == "/readyz" {
        "api (gstn api GET /healthz)"
    } else if path.starts_with("/-/confirm/") {
        // M3 S2: the person presses the act-as confirmation (ADR-0025 §5).
        "browser only (the act-as confirmation; a web session with CSRF, ADR-0025)"
    } else if path.starts_with("/-/auth/") {
        // M2 MR4: the browser sign-in (OIDC redirects and cookies).
        "browser only (OIDC sign-in; gstn uses a personal access token, ADR-0021)"
    } else if path.starts_with("/api/portal-widgets/") {
        // ADR-0036: widget data for the PFS portal's home page.
        "portal only (the PFS portal reads it with its own access token; every other credential is refused, ADR-0036)"
    } else if path.contains(".git/") {
        "git (auth git-credential makes plain git clone/push work)"
    } else {
        "web (browser pages; not an API)"
    }
}
