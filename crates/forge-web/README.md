# forge-web

**Responsibility**: the HTTP layer — the route registry (ADR-0010,
ADR-0015), the one dispatcher for namespace URLs, request ids, token
authentication (ADR-0019 §7), the single error renderer, timeouts, Smart
HTTP fetch (M1 phase 9 MR3; git only through forge-git's Smart HTTP API),
and serving. **Handlers never decide**: the registry calls
`forge_auth::prove(principal, def.action, ctx)` and hands the handler the
admitted proof.

**SSH git transport** (M4 C13, ADR-0033, runbook `ssh-transport`):
`forge_web::ssh` — `SshServer::new(router, authenticator, host_key, public,
limits)` and `ssh::serve(listener, server, shutdown)`; host keys
`ssh::generate_host_key` / `ssh::load_host_key`. A git command over SSH is
served by the **same router**: `ssh::bridge` turns it into the Smart HTTP
requests (`info/refs`, `git-upload-pack` per v2 request, one
`git-receive-pack`) with `Principal::ssh_key` (the `read_repository` +
`write_repository` scopes) as a request extension, so the dispatcher,
`authorize()`, the push path and the fetch checks are Smart HTTP's own.
Codes: FG-GIT-0033 (not a git command), FG-GIT-0034 (protocol v2 needed),
FG-GIT-0035 (connection bounds), FG-GIT-0036 (the transport failed). The
caller's SSH keys: `GET|POST /api/v1/user/ssh-keys`, `DELETE
/api/v1/user/ssh-keys/{id}` (`routes::ssh_keys`; adding is session-only).

**Public API**
- `app(AppState, AppConfig) -> Result<Router, ForgeError>` — the product
  router (routes come only from `app::registry()`).
- A handler is an `Endpoint<S, R, B = ()>`: `async fn(state, Dispatched<R, B>)
  -> impl IntoResponse` (`B` is the parsed body of a body route, `input()`).
  `Dispatched<R, B>` (private fields, no `Clone` / `Default`,
  `compile_fail` doctests in `src/registry.rs`) is built only by the
  registry's `admit()`, which checks `proof.action() == def.action`
  (`FG-SYS-0001 reason=proof_action_mismatch` otherwise) — so a handler cannot
  be called outside the registry and a proof for another action is refused
  (ADR-0015 MR4 musts a–c). It exposes `proof()` (action, target id,
  context), `ctx()`, `principal()`, `method()`, `headers()`, `raw_query()`,
  `tail()` (the validated segments after a route word), `canonical_path()`,
  `via_tombstone()`, `project()` (the `ProjectRecord` a project was loaded
  from) and `repository()` (the project's `ProjectRepository { id, state }`
  the resolver read with the path, scoped project routes; MR3) — all
  revealed only after `authorize()` — `caller()` (the authenticator's
  `CallerProfile`: username, display name, flags, token scopes; phase 8b
  MR6) and `into_body()`.
- `registry::Registry::route(Verb, path, Action, summary, handler)` — a fixed
  path deciding on the instance (`InstanceCtx`); `route_with(.., loader,
  handler)` — a fixed path deciding on what a `Loader` loads (one lookup;
  `Lookup::Found { ctx, canonical, tombstone, project }` or `Lookup::Unresolved`,
  which `prove()` denies). The only way to add a route (a test fails on
  `Router::new` / `.route("..")` / `.nest` outside the registry). Every
  non-public fixed route gets token authentication and then the
  authentication guard: no authenticated `Principal` → `FG-AUTH-0001` before
  anything is loaded. Public routes never look at credentials and decide as
  anonymous. An invalid or duplicate path is a startup error (`FG-WEB-0004`).
- `registry::Registry::route_with_body(Verb, path, Action, summary,
  max_body_bytes, loader, handler)` (M1 phase 8b MR6) — a fixed write route
  with a strict JSON body `B: RequestBody` (`Deserialize` +
  `utoipa::ToSchema`, `#[serde(deny_unknown_fields)]`). Order:
  authentication → `body::read_json` (`Content-Type: application/json`
  else `FG-WEB-0006 reason=content_type`; the route's cap, 1 ..= 64 KiB and
  never above `AppConfig::body_limit_bytes`, from `Content-Length` or while
  streaming → `FG-WEB-0009` 413; a stalled body → the server's read-idle
  timeout; bad JSON → `FG-WEB-0006 reason=json_syntax | unknown_field |
  missing_field | type`, field names and positions logged, never values)
  → `BodyLoader::load(state, parts, &B, viewer)` → `prove()` → `admit()` →
  handler. A safe verb, a public action or a cap out of range is
  `FG-WEB-0004`. `Registry::responds::<T>(verb, path)` documents a fixed
  route's `200` body (OpenAPI).
- `registry::Registry::scoped(RouteScope, Verb, ScopedRoute, query_key,
  Action, summary, handler)` — a namespace URL for the dispatcher; unique by
  `(scope, verb, route, query_key)`. Public actions take `InstanceCtx` (they
  never resolve); non-public scoped routes are `Project` / `ProjectGit` with
  `ProjectCtx` for now (group / user contexts join with their first route).
  `is_public_word(verb, route)` is true only when every route with the word is
  public; a word (per verb) that mixes public and non-public routes is refused
  (`word_mixes_public_and_non_public`). A registration that does not fit
  (scope, query key, verb, context, mixed word) is `FG-WEB-0004`. `Verb::Head` is registered explicitly for scoped routes
  (a fixed `GET` also answers `HEAD`, axum).
- The dispatcher (`src/dispatch.rs`, the router's fallback; ADR-0015 "判定の
  順序"): (1) `parse_web_path(req.uri().path(), req.uri().query())` on the raw
  path; (2) the vocabulary — no scoped route for `(verb, route)` is
  `FG-WEB-0001` (never the shell: `/api/…`, dumb HTTP, an unrouted verb /
  git until routed); (3) `service` is part of the git route; (4) a public
  word answers the shell without credentials or the database, any other
  word needs an active principal; (5) **exactly one**
  `NamespaceResolver::resolve` call, the route chosen by the resolved kind +
  the word (none: `kind_mismatch`); (6) `prove()` — absent, deleted
  tombstone, kind mismatch and invisible answer byte-identical `FG-REPO-0005`
  (only the log `reason` differs); (7) a `moved` path redirects (`302`,
  `Cache-Control: no-store`, `Location` built from validated segments, query
  dropped) only after `authorize()` allowed and only for a safe verb that is
  not a push (`namespace.redirected`, warn, `outcome=redirect`); the
  upload-pack POST through a `moved` path is served in place after
  `authorize()` allowed (`outcome=served`: git keeps POSTing to the old
  path when the `302` answered its retry after a `401`; ADR-0015
  amendment MR3); otherwise the admitted proof reaches the handler. The resolver call is bounded by
  `AppState::lookup_timeout` (`FG-WEB-0002 operation=namespace_resolve`).
- Routes (MR4): `GET /api/v1/namespaces/resolve?path=` (`PathResolve`:
  `{ namespace_id, kind, canonical_path, moved }` plus, since MR5, the
  owner's id under the kind's key — `project_id`, `group_id` or `user_id` —
  after `authorize()` allowed; `Cache-Control: private, no-store`; a
  missing / repeated / malformed `path` is `FG-WEB-0006 reason=param_invalid
  param=path` since phase 8b MR6, without a lookup) and the SPA shell (`WebShell`,
  `src/routes/shell.rs`: the same bytes for every page — namespace home,
  `/-/tree` `blob` `blame` `commits` `commit` `compare` `branches` `tags`
  `settings` `members`, group `settings` / `members`, `/-/projects/{id}/…`;
  GET and HEAD).
- Web UI (M2 MR2, ADR-0022 §2 / §3, ADR-0015 Amendment M2):
  - `src/ui.rs`: with the feature **`embed-ui`** the shell is the embedded
    `web/dist/index.html` (rust-embed, embedded in every profile) and its
    files are assets; `build.rs` fails the build when `web/dist` is missing,
    has a sub-directory or an extension outside the allow-list (cargo never
    runs npm: `cd web && npm ci --ignore-scripts && npm run build` first).
    Without it the shell is the placeholder and `forge doctor` warns
    `web.ui placeholder` (`ok web.ui embedded (index.html sha256 <12>)` with it).
  - `GET|HEAD /-/assets/{file}` (`src/routes/assets.rs`, `WebShell`, public,
    one segment): exact embedded names only, else `FG-WEB-0001`
    (`rule=unknown_asset`, never the shell); `Cache-Control: public,
    max-age=31536000, immutable`, `Vary: Accept-Encoding`, the build's
    `.br` / `.gz` when `Accept-Encoding` allows (nothing compressed at run
    time); `Content-Type` from the extension allow-list.
  - `src/security_headers.rs`: the one middleware (outermost) with the
    ADR-0022 §3 table — shell / asset (`'self'` CSP), API (`default-src
    'none'`, `private, no-store` unless the route set it), raw / archive
    (`sandbox`), `/-/auth` (`no-store`), other, Smart HTTP (untouched) — plus
    nosniff, `Referrer-Policy`, COOP, `Permissions-Policy` and the optional
    HSTS (`AppConfig::hsts`). A class comes from the handler's marker
    (`ResponseClass::Shell` / `Asset`), else from the raw path, so an error
    on an asset path never gets the asset's year-long cache.
  - Tests: `src/web_ui_tests.rs` (the shell's SHA-256 is the same on every
    path; unknown assets; every class's headers; with `--features embed-ui`
    also every built asset and the br / gzip choice).
- Route (MR5, `src/routes/projects.rs`): `GET|HEAD /api/v1/projects/{id}`
  (`ProjectRead`; HEAD is the GET route without the body). One
  `ProjectAccessLoader::load_project` call per request (bounded by
  `lookup_timeout`, `FG-WEB-0002 operation=project_load`), then `prove()`:
  no such id, an invisible project, pending deletion to a caller who cannot
  see the project are byte-identical `FG-REPO-0005`; an id that is not a
  plain positive decimal is one byte-identical `FG-WEB-0006
  reason=param_invalid param=id` 400 (phase 8b MR6, no lookup);
  pending deletion to a caller who can see it is `FG-REPO-0006`, a Guest
  `FG-AUTH-0003`, a token without `read_api` / `api` `FG-AUTH-0002` (on a
  visible project). The body comes from `project_view(proof, record)`, the
  one builder of a project's API shape: `{ id, namespace_id, path, name,
  display_name, description, visibility, created_at, role }` (`role` = the
  caller's effective role or `null`; there is no `kind` since ADR-0023);
  `Cache-Control: private, no-store`, `Vary: Authorization, Cookie`.
- Route (M1 phase 8b MR6, `src/routes/users.rs`): `GET|HEAD /api/v1/user`
  (`UserSelfRead`, `read_api`): `{ id, username, display_name, is_admin,
  is_agent, token_scopes }` from the principal and what the authenticator
  read with the token (`TokenIdentity`, no second lookup); `is_admin` is the
  account flag. `Cache-Control: private, no-store`.
- Routes (`src/routes/clients.rs`, runbook cli-distribution): `GET /api/v1/clients`
  and `GET /api/v1/clients/gstn/{target}/binary` (`ClientDownload`,
  `read_api`, any active signed-in user, never CI or act-as): the `gstn`
  binaries of `AppState::clients` (`clients.dir`, default
  `<forge dir>/../share/forge/clients`; `manifest.json` written by the image
  build). `{target}` is a closed enum (`windows-x86_64`, `linux-x86_64`),
  never a path; the file name is fixed per target. Unknown / not shipped:
  `404 FG-WEB-0012`; a broken manifest or a size mismatch: `500
  FG-WEB-0013` (also an empty client directory configuration, and a
  listing whose manifest entries are all unservable). Every file operation
  and streamed chunk is bounded (10 s), a whole download by 10 minutes; a
  download that fails after its 200 logs `forge.clients.download_incomplete`
  once (`reason`, `sent`, `expected`).
- Routes (`src/routes/installer.rs`, ADR-0042): `GET /-/gstn/install.ps1` and
  `GET /-/gstn/install.sh` (`ClientInstallerRead`, **public**: the same body
  for everyone, never act-as): the one-line installer templates
  (`installer/install.ps1`, `installer/install.sh`) with `web.base_url`'s
  origin (`AppState::web_origin`) written in, `text/plain; charset=utf-8`,
  `no-store`. The origin is written only when it is `http(s)://` + host /
  port characters; no base URL or an unsafe one is `500 FG-WEB-0014`. The
  scripts fetch the binary through `ClientDownload` with a token they read
  without echo and pass on stdin only.
- Routes (M1 phase 8b MR7b, `src/routes/lists.rs`): `GET|HEAD /api/v1/projects`
  (`ProjectList`) and `/api/v1/groups` (`GroupList`), `read_api`, any active
  signed-in user. Every row is decided again by `authorize()` (projects:
  `prove(ProjectRead)` + `project_body`; groups: `authorize(GroupRead)`),
  never in SQL. One `ProjectPageLoader` / `GroupPageLoader` call per page
  (`AppState::lists`, `Lists::new(projects, groups, keys)`; `forge serve`
  always sets it; without it `FG-SYS-0001 reason=lists_unconfigured`),
  scanning at most `SCAN_BUDGET` = 1000 rows (+1 to know whether more
  exist); a budget-cut page is short with `has_more`. `limit` 1..=100
  (default 20), `cursor` = an AEAD cursor of the last consumed id bound to
  the list and the caller (`FG-WEB-0006 cursor_invalid`); other parameters
  `FG-WEB-0006 param_invalid`. Answer `{ items, next_cursor, has_more }`;
  `FG-WEB-0002 operation=project_page|group_page` on a slow scan.
- Routes (M1 phase 8b MR8, `src/routes/members.rs`, `src/routes/protected_refs.rs`):
  `GET|POST /api/v1/projects/{id}/members`, `PATCH|DELETE
  /api/v1/projects/{id}/members/{user_id}`, the same under
  `/api/v1/groups/{id}/members`, `GET|POST /api/v1/projects/{id}/protected-refs`
  and `PATCH|DELETE /api/v1/projects/{id}/protected-refs/{rule_id}`. Lists:
  `MemberList` / `ProtectedRefList` (`read_api`; a project's as `ProjectRead`
  — a Guest of a private project is `FG-AUTH-0003`; a group's for every
  signed-in user); members are paged by user id (`limit` 1..=100, default 20,
  `after` = the previous `next_after`). Changes: `MemberManage` /
  `ProtectedRefManage` (`api`). The loader reads the project or group and,
  for a change or removal, the member's **direct** role or the rule's stored
  level (the decision's `from`, never the request's; a non-member is decided
  as `MembershipChange::Missing`, an absent rule as `from = to = None`, an
  unreadable rule as Owner-level); forge-hosting decides again in the
  transaction, where the last-owner fact is computed (`FG-AUTH-0003
  reason=last_owner`, 403). Agents are refused every change (`reason=
  agent_token`). Answers: the member / rule re-read after the commit (`201`
  for a create, `200` for a change), `204` for a delete (`Registry::
  responds_no_content`); a duplicate pattern is `FG-REPO-0017` (409), a bad
  one `FG-REPO-0013` (400, parsed after the decision), a non-member
  `FG-REPO-0010 not_member` (409), an absent rule `FG-REPO-0005`.
- Routes (M3 R1a, `src/routes/merge_requests.rs`, ADR-0024): `GET|POST
  /api/v1/projects/{id}/merge-requests` (`MergeRequestList`, `read_api`; `state` open
  (default) | closed | merged | all, `limit` 1..=100, `before` = the previous
  `next_before`; `MergeRequestCreate`, `api`), `GET|PATCH
  /api/v1/projects/{id}/merge-requests/{iid}` (`MergeRequestRead` / `MergeRequestUpdate`)
  and `POST …/{iid}/close`, `…/{iid}/reopen`. The loader reads the project (with its
  repository) and the row by iid; an invisible project and a missing iid answer the same
  `FG-REPO-0005`. Branch names (`name` or `refs/heads/name`) are checked before any lookup
  (`FG-WEB-0006` `not_a_branch` / `source_equals_target` / `invalid_ref_name`); forge-review
  (`AppState::with_review`, `review_unconfigured` without it) decides again inside the
  transaction and checks the branches exist (`FG-REPO-0023`). Answers: the merge request
  re-read (`201` for a create, `200` otherwise, also when nothing changed);
  `FG-REVIEW-0001` (409) for a second open one between the same branches. Tests
  `tests/merge_request_routes.rs`. Plan 18 S5: `POST …/{iid}/pipeline` (`PipelineCreate` on
  the project, `routes/merge_requests/pipeline.rs`, forge-pipelines' `run_merge_request`): the
  merge request pipeline on the current target, `202` `queued` / `exists` / `computing`; tests
  `tests/pipeline_routes.rs`. M3 R1b: `POST …/{iid}/version-refs/purge`
  (`MergeRequestVersionRefsPurge`, session only — every token is FG-AUTH-0002
  `session_required` —, administrators; body `{"versions": [n…]}` or `{}`; answers
  `{"iid","purged","already_purged"}`; FG-REVIEW-0002), tests
  `tests/merge_request_purge_route.rs`. M3 R2 (`routes/merge_requests/versions.rs`, all
  `GET`, `MergeRequestRead`): `…/{iid}/versions` (`VersionsBody`), `…/versions/{version}/diff`
  (`merge_base..head` through `Browser::merge_request_compare`; `VersionDiffBody`),
  `…/compare?from=&to=` (versions, `head..head`; `VersionCompareBody`) and `…/mergeability`
  (the stored status, never enqueues; `MergeabilityBody`); an unknown or purged version is
  FG-REPO-0023 `ref_not_found` before any git; the M2 commit / diff bodies are reused
  (`history::commit_body` / `diff_body`); `browse::Target::of` / `answer` take any context
  whose loader read the project row. Tests `tests/merge_request_version_routes.rs`.
  M3 R4 (`routes/merge_requests/merges.rs`): `POST …/{iid}/merge` (`MergeRequestMerge`,
  loader `MergeRequestToMerge` with the target's protection; body `{ sha, method?,
  delete_source_branch?, message? }`; `202` `MergeAttemptBody`; the handler stores the
  request's session or token id) and `GET …/{iid}/merge` (`MergeRequestRead`,
  `MergeStatusBody { iid, merge }`). The registry documents `202` (`responds_accepted`). The
  merge job runs in `forge serve` (forge-cli `serve_merges.rs`). Tests
  `tests/merge_request_merge_routes.rs`.
  M3 R5 (`routes/merge_requests/approvals.rs`): `POST …/{iid}/approve`
  (`MergeRequestApprove`, body `{ sha }`, `ApprovalAnswerBody`), `POST …/{iid}/unapprove`
  (`MergeRequestUnapprove`), `GET …/{iid}/approvals` (`MergeRequestRead`,
  `ApprovalStateBody` with `blocked_by`), `GET /api/v1/projects/{id}/approval-rules`
  (`ProjectRead`), `PUT|DELETE …/approval-rules/{name}` (`ApprovalRuleManage`). Tests in
  `tests/merge_request_merge_routes.rs`.
  M3 R6: `GET …/{iid}/status` (`routes/merge_requests/status.rs`, `MergeRequestRead`,
  `MergeRequestStatusBody`, the stable contract `docs/api/merge-status.md`),
  `GET|PUT /api/v1/projects/{id}/merge-settings` (`ProjectRead` / `MergeSettingsManage`) and
  `PUT …/merge-settings/codeowners-enforcement` (`CodeownersEnforcementToggle`; the loader reads
  the highest protection) in `routes/merge_requests/settings.rs`;
  `PUT|DELETE …/protected-refs/{rule_id}/merge-rule` (`routes/protected_ref_merge_rules.rs`,
  `ProtectedRefManage` at the rule's own level; `ProtectedRefBody.merge_rule`, and `warnings:
  ["required_checks_unreportable"]` on a put requiring checks before C1). The push path gets the
  direct-push ban from the snapshot (FG-GIT-0017) — judged in this handler only, before
  receive-pack, until X8's pre-receive hook. `PUT …/merge-settings` is proved on
  `MergeSettingsCtx` (a loosening change needs the highest protection's role). Tests in
  `tests/merge_request_merge_routes.rs`.
  M3 R3 (`routes/merge_requests/discussions.rs`): `GET …/{iid}/discussions`
  (`MergeRequestRead`; `DiscussionsBody`, each thread with `outdated`), `POST
  …/{iid}/discussions` (`StartDiscussion { body, position? { version, path, side, line } }`)
  and `POST …/discussions/{discussion_id}/notes` (`AddNote`) as `MergeRequestComment`, `POST
  …/discussions/{discussion_id}/resolve` / `…/unresolve` as `DiscussionResolve` (loader
  `DiscussionToResolve`: project, merge request and thread; any missing is FG-REPO-0005).
  Bodies are stored and returned as written (never rendered); FG-REVIEW-0004 (422) for a
  position outside the version's diff; FG-REVIEW-0005 (409) past a cap. Every thread carries
  `outdated` and `outdated_unknown`; a write's answer never fails after its commit (an
  `outdated` that cannot be computed is `outdated_unknown`). Tests
  `tests/merge_request_discussion_routes.rs`.
- OpenAPI (phase 8b MR6): request / response schemas come from the Rust
  types through utoipa (`RouteDef::request` / `response`, `SchemaDoc`):
  `ProjectBody` (the `project_view` shape), `UserSelf`, `Resolution`; body
  routes carry `requestBody` and `x-forge-max-body-bytes`; `{id}` is a
  positive int64. Every object schema is strict (`additionalProperties:
  false`, tested) and the document is deterministic.
- Routes (M1 phase 9 MR3, `src/routes/git.rs`, `src/git_stream.rs`; all
  `RepoRead`, `RouteScope::ProjectGit`): `GET|HEAD
  {path}.git/info/refs?service=git-upload-pack` (HEAD: headers only, no
  git) and `POST {path}.git/git-upload-pack`. A `service` other than
  exactly one known value is `FG-WEB-0007` (400, from the parser, before
  authentication). After `authorize()`: a repository still `provisioning`
  is `FG-REPO-0016` (503); the POST checks `Content-Type`
  (`application/x-git-upload-pack-request`) and `Content-Encoding`
  (gzip / identity; `FG-GIT-0014`), takes a body-read slot (`BodySlots`,
  sized like git's stream pools: `FG-GIT-0004 reason=body_reads` /
  `principal_body_reads`), reads the whole body within `body_timeout` (≤
  `fetch_request_max_bytes` raw and decompressed → `FG-GIT-0013`; idle /
  total → `FG-WEB-0002 operation=git_request_body`; a vanished client →
  `FG-GIT-0015 phase=request_body`), parses it
  (`forge_git::upload_request`; `sparse` filters refused), and runs `Git::check_wants` — every want
  reachable from a ref (ADR-0007 option (a)) — before upload-pack; an
  unreachable want is answered in-band (200, one `ERR` packet with the
  user message and the request id; `FG-GIT-0014 reason=want_unreachable`
  logged once). Responses: `Cache-Control: private, no-store`, `Vary:
  Authorization`; git's stdout streams through `GitResponse` (success
  logged as `forge.git.served` with bytes, `wants`, `check_ms`; a git
  failure is logged and the body is cut; a dropped body kills git with
  `abort_client_disconnected()` and logs `FG-GIT-0015`). Stream key
  `user:<id>`. The git POSTs are exempt from the request timeout:
  `AppConfig::git_rpc_timeout` (`git.http.timeout_ms`, 1 h) bounds them
  instead.
- Routes (M1 phase 9 MR4, `src/routes/git_push.rs`; `RepoPush`,
  ADR-0008 option B): `GET|HEAD {path}.git/info/refs?service=git-receive-pack`
  and `POST {path}.git/git-receive-pack`. The project-level `RepoPush`
  is proved by the dispatcher before the body is read; a push through a
  `moved` tombstone stays `FG-REPO-0005 reason=tombstone_push`. The POST
  reads the command section under a body-read slot (`PushBody`,
  `body_timeout`), parses it strictly (`forge_git::receive_request`: ≤ 1000
  commands, ≤ 1 MiB, `report-status` required, `push-cert` refused, every
  ref through `RefName::parse` / the hex-like check `FG-GIT-0011`), loads
  the protection snapshot once (`ProtectionLoader`), classifies each update
  (create / delete; an existing tag moved = force; a protected branch whose
  new commit exists is checked with `Git::fast_forwards`) and decides every
  ref with `forge_auth::authorize_ref_updates` (handlers never call
  `authorize()`). Any denial: the body is drained (≤ 64 MiB), git is not
  run, the whole push is answered in-band (`unpack ok`, `ng <ref> <FG code>
  <user message>` / `atomic push failure`, side-band 2 with the request
  id), one log line. Otherwise receive-pack gets the original decoded bytes
  verbatim (`-c receive.denyNonFastForwards=true` when a protected branch
  is updated, `receive.maxInputSize = push_max_bytes`); its answer streams
  back through `ReportRewriter` (git's `non-fast-forward` on a protected
  ref becomes `FG-GIT-0007`). Once the body is complete receive-pack runs
  in its own task (a disconnect cannot kill it mid ref-update); after it
  exits the applied refs' kinds and commits are read (10 s each),
  `forge.git.push_applied` is logged, then `PushRecorder::record_push` is
  tried 3 times within 30 s, else `FG-GIT-0012`. The commits the push
  introduced (M3 R5, ADR-0024 §8.3) are listed against the ref snapshot
  taken before receive-pack started and written as `push_commits` rows in
  the same record; every listing logs `forge.git.push_commits_listed`
  (`refs`, `listed`, `snapshot_ms`, `listing_ms`), an incomplete one
  (`cap` 20 000, `deadline`, `snapshot_failed`, `git_failed`) one
  `FG-GIT-0016` warn. The final record attempt sends no commits (the audit
  row survives a store slowed by the rows: `reason=record_fallback`); the
  attempts before it end 10 s early to keep that time. git's probe request
  (`0000`) is answered without git. The token id that authenticated the
  request is kept as a request extension (`Dispatched::credential_id`) for
  the record.
- Routes (M2 MR7, `src/routes/browse.rs`; `RepoBrowse`, `read_api`,
  ADR-0015 Amendment M2): `GET /api/v1/projects/{id}/repository/refs[?type=]`,
  `…/resolve?spec=`, `…/tree?ref=&path=`, `…/blob?ref=&path=`. The loader
  (`RepositoryOf`) reads the project by id once (`ProjectRecord.repository`
  since MR7); after `prove()` a `provisioning` repository is `FG-REPO-0016`,
  an unknown ref / path `FG-REPO-0023` (`reason`). Query parameters are
  strict (`FG-WEB-0006`: unknown, repeated, missing `ref` / `spec`, a path
  with an empty / `.` / `..` / control segment) and percent-decoded once.
  `tree` lists ≤ 5 000 entries, `blob` ≤ 1 MiB of text (`binary: true`
  without content for NUL / non-UTF-8), both with `truncated`.
- Routes (M2 MR8, `src/routes/history.rs`; `RepoBrowse`, `read_api`): `GET
  …/repository/commits?ref=&path=&limit=&cursor=` (keyset cursor that continues from the commit the
  first page read; `next_cursor`, `has_more`), `…/commits/{oid}` (full id only; `CommitOf` loader, the
  oid is checked after `authorize()`; message + diff against the first parent), `…/compare?from=&to=`,
  `…/blame?ref=&path=`. Diffs carry per-file `patch` (`""` for a change without hunks), `binary`,
  `omitted` (`too_large` / `total_cap` / `not_utf8`) and `truncated`; blame returns hunks and the
  commits they name. Same access path and strict query parameters as the MR7 routes; a cursor that
  does not belong to the path is `FG-WEB-0006 reason=cursor_invalid`.
- Routes (M2 MR7, `src/routes/content.rs`; `RepoRead`, `read_repository`,
  cookies accepted — `Surface::Content`): `GET|HEAD {path}/-/raw/{ref}/{file…}`
  and `{path}/-/archive/{ref}.{zip|tar.gz}`. raw ≤ 4 MiB is read whole and
  typed (image only when the extension and the magic bytes agree; SVG /
  HTML / XML / PDF always `application/octet-stream` + `attachment`; UTF-8
  without NUL `text/plain; charset=utf-8`), larger files stream as
  octet-stream; archives stream (`git archive`, prefix
  `<project>-<commit 12>/`). RFC 6266 `Content-Disposition`, `private,
  no-store`, `Vary: Authorization, Cookie`; the CSP sandbox, `nosniff` and
  CORP come from `security_headers`. `HEAD` starts no stream. The streams go
  through `GitResponse` (cut on failure, `FG-GIT-0015` on disconnect).
  `app::registry_without_content_routes()` (`test-support`) is the product
  list without these two words, for tests that mount an echoing route.
- Every finished push task drops the repository's cached browse ref list
  (`RefsChanged` in `routes/git_push.rs`).
- `AppState::with_smart_http(SmartHttp::new(git, storage,
  GitHttpLimits).with_push(protection, recorder))` (`SmartHttp::browse`: the
  browse handle, `with_browse_limits` for tests) — `forge serve` always sets it (storage root required,
  git HOME = storage root, pools and timeouts from `git.http.*`); without it
  a git route is `FG-SYS-0001 reason=smart_http_unconfigured`, and without
  `with_push` receive-pack is `FG-SYS-0001 reason=push_unconfigured`.
- `AppState::new(version, probes, authenticator, Lookups { namespaces,
  projects })` — the authenticator (`forge_core::Authenticator`) and the
  lookups (`forge_core::NamespaceResolver`, `ProjectAccessLoader` —
  `load_project`, one statement with the access facts and the details — each
  `Arc<dyn …>`) are required; `forge serve` passes the database
  (`forge_db::tokens::authenticate`, `forge_db::resolve`), so forge-web never
  depends on forge-db. `with_lookup_timeout` (serve: acquire + statement
  timeout + 1 s).
- `app::with_registry(registry, state, config)` — feature `test-support`
  only (`#[doc(hidden)]`): the product middleware around a test's own
  registry. forge-web enables the feature for its own tests through a
  dev-dependency on itself, so it is on in `cargo build --workspace
  --all-targets`; CI fails if any `test-support` feature appears in the
  `forge` binary's normal graph (`cargo tree -p forge-cli -e
  normal,features`).
- `app::PLANNED` — actions with matrix rows but no route yet; an action leaves
  the list in the commit that routes it.
- `Ctx` extractor — `request_id` and `lang` (from `Accept-Language`: ja / en /
  id, Japanese otherwise); `ctx.fail(err)` → `ApiError`.
- `ApiError` — renders `{ error_code, user_message, request_id }` only (plus the
  feed's fixed `reason` for FG-INT-0007 and, plan 18 S5, the fixed `hint` word
  `merge_queue` for FG-CI-0013, `error::HINTS`), sets
  `Content-Language`, and logs the failure once (`telemetry::log_failure`).
  Every 401 carries `WWW-Authenticate: Basic realm="GitStation",
  charset="UTF-8"` and `Bearer realm="GitStation"` (the one place for the
  challenge; never on 403 / 503).
- `server::bind(addr)` (`FG-SYS-0004`), `server::serve(listener, router,
  ServerLimits, shutdown)` on hyper directly: header-read timeout (slowloris),
  connection limit, shutdown grace (`FG-SYS-0005` when exceeded), accept
  failures logged as `FG-SYS-0007`; `server::shutdown_signal()` (SIGINT and
  SIGTERM; `FG-SYS-0006` when a handler cannot be installed).
- `generated_documents(version)` and the `gen-authz` binary write
  `Git/docs/authz/routes.generated.json`, `Git/docs/authz/matrix.generated.json`
  and `Git/docs/api/openapi.json`.

**Middleware** (outermost first): request id (always generated by the server;
a client `X-Request-Id` is logged as `client_request_id`) + access log →
request timeout (`FG-WEB-0002`) → panic catcher (`FG-SYS-0001`) → body
limit (`DefaultBodyLimit` for axum extractors and the `BodyLimit` extension
the registry's JSON bodies read) → fixed routes → the dispatcher as the fallback (`FG-WEB-0001` for a
path in no table) and `FG-WEB-0003` for a wrong method on a fixed path
(`Allow` kept). Every logged path goes through `log_safe_path` (256
characters, control / invisible characters escaped). The authenticator
travels as a request extension; on non-public fixed routes: token
authentication → guard → load → prove → handler.

**Token authentication** (`src/auth.rs`, step D3 MR3): `Authorization: Bearer
<token>`, or `Authorization: Basic` whose **password** is the token (git's
form; the username is ignored and never logged; a user password is never a
credential). A valid token inserts `Principal::authenticated(owner, is_admin,
true, Credential::Token(scopes))` — an administrator's token without the
`admin` scope has no administrator rights (`Principal::admin_rights`); the
`Authorization` header is then removed before the handler. No header → no
principal. Two headers, or a header on top of an existing
principal → `FG-AUTH-0001 reason=ambiguous`; an unreadable header →
`reason=malformed_header`; another scheme → `reason=unsupported_scheme`.
The authenticator's `FG-AUTH-0001` (malformed / unknown / mismatch / revoked
/ expired) and `FG-AUTH-0004` (owner_disabled) are logged once as
`forge.auth.token_rejected` (`request_id`, `error_code`, `reason`, `scheme`,
`public_id`); `FG-DB-0001` stays a 503 (never a 401) and is logged by the
renderer. Header values, tokens and usernames never reach a log
(`tests/token_principal.rs` captures the logs and checks). The log fields
are `reason`, `public_id` and `user` (the internal id, as FG-AUTH-0004's
diagnosis records it); there is no separate `context` string. A missing
request id is `FG-SYS-0001 reason=request_id_missing`, never a fresh id.

**Bounded authentication**: `BoundedAuthenticator::new(inner, permits)` wraps
any `Authenticator` in a semaphore (0 → 1 permit). `forge serve` uses
`max(1, database.write_max_connections / 2)`: each lookup takes a write
connection, so a flood of random well-formed tokens cannot starve writers.
Waiting for a permit is bounded by the request timeout (`FG-WEB-0002`).
Per-client (IP) rate limiting is **open** (ADR-0019 MR3 amendment).

**Error codes owned**: FG-WEB-0001 RouteNotFound, FG-WEB-0002 RequestTimeout,
FG-WEB-0003 MethodNotAllowed, FG-WEB-0004 RouteRegistryInvalid, FG-WEB-0007
SmartHttpServiceUnsupported (raised by forge-core's parser), FG-REPO-0016
RepositoryNotReady (Smart HTTP), FG-SYS-0004
ServerBindFailed, FG-SYS-0005 ServeFailed, FG-SYS-0006 SignalHandlerUnavailable,
FG-SYS-0007 AcceptFailed (runbook `server-start-failed`), FG-GIT-0016
PushCommitsIncomplete (warn, M3 R5 round 5: the push's introduced-commit listing; runbook
`merge-blocked`).

**Commands** (in `Git/`)

| Purpose | Command |
|---|---|
| Regenerate manifests and OpenAPI after changing routes or the matrix | `cargo run -p forge-web --bin gen-authz` |
| Check they are current | `cargo run -p forge-web --bin gen-authz -- --check` |
| Run the server | `cargo run -p forge-cli -- serve --bind 127.0.0.1:8080` |

**Deferred (from review, tracked)**
- Done in M1 phase 8 MR4: `authorize()` is unskippable (the registry proves
  and admits; handlers take `Dispatched<R>`). Still open: a test that
  compares the served route table with `registry().defs()` instead of the
  text scan.
- `Resource::Project` carries no `via`: an invisible project behind a moved
  path is logged `reason=not_visible` plus `via=moved` and `tombstone_id`
  (not `tombstone_not_visible`) on the dispatcher's project routes (ADR-0015
  Amendment MR4).
- A response-time floor for the resolve / dispatcher paths (ADR-0015
  Amendment MR3) and resolve rate limiting (M2).
- Done in M1 phase 9 MR0 (`src/server.rs`, runbook connections): per-peer
  and global connection caps (`FG-WEB-0008`, 503 + `Retry-After`, refused
  before any request is read), keep-alive lifetime / request count (close
  after the running request), response-write idle timeout, request-body
  read-idle timeout (`server.read_idle_timeout_ms`, armed only while a
  handler waits on the body; at least `git.http.idle_timeout_ms`, checked at
  load) and, for JSON bodies of API write routes, a total deadline
  (`server.body_read_timeout_ms`, default 10 s, at most `keep_alive_max_ms`:
  `FG-WEB-0002 operation=request_read kind=total`; a body stream error that is
  not the idle timeout is `kind=aborted`). The peer is the socket address (IPv6 counted by /64): no trusted-proxy setting exists, so behind a reverse proxy
  `server.max_connections_per_peer` caps the proxy as a whole. Still open: a
  body-limit (413) test — `DefaultBodyLimit` has no consumer yet (every body
  reader sets its own cap; the first extractor route in phase 8b needs it).
- Log-capture tests asserting `error_code` + `request_id` on failures and the
  access log.
- Done in M1 phase 9 MR3: git POSTs have their own timeout and the
  request body / git stream their idle timeouts. Still open: the token
  authentication of a git POST waits for its permit under the 1 h git
  timeout, not the request timeout (a permit flood can hold a git POST
  longer); `check_ms` as a metric; hiding `object-info` from the v2
  advertisement (forge refuses the command).
- From M1 phase 9 MR4 (tracked): `source_ip` of a push record (needs a
  trusted client address behind the reverse proxy); a push touching a
  protected branch cannot force-update an unprotected branch in the same
  push (`receive.denyNonFastForwards` applies to the whole push — fixed by
  the M3 pre-receive hook); git's own `non-fast-forward` refusal is per ref
  (the rest of that push may apply).
- JSON / path / query rejections wrapped into `ApiError` before the first
  route that takes a body (phase 8).
- `gen-authz --check` in CI and self-heal (needs cargo in the gate runner).
- OpenAPI types the `{id}` of `/api/v1/projects/{id}` as a string and has no
  response schema yet (utoipa, MR6); the repository state is not part of
  the project view (ADR-0015 Amendment MR5).

**Gotchas**
- OpenAPI is generated from the registry with `serde_json` for now; request /
  response schemas (utoipa, per ADR-0010) join with the resource routes.
- `GET /readyz` (public) runs `AppState::probes` (`forge_core::readiness::ReadinessProbe`; the database today) in order, each bounded by `probe_timeout` (3 s); the first failure answers with its own code (FG-DB-0001, 503) or FG-WEB-0005. The body is `{"status":"ok"}` or the standard error body — never host names. forge-web does not depend on forge-db: `forge serve` passes the probes.

**Tests**: `cargo nextest run -p forge-web` (no network beyond loopback;
`tests/token_principal.rs` uses a fake authenticator; `src/dispatch_tests.rs`
a scripted resolver that counts calls and the shared
`tests/fixtures/url-vectors.json`; `src/routes/projects_tests.rs` a
scripted project loader that counts calls; `tests/member_roles.rs`,
`tests/namespace_tombstone_routes.rs` and `tests/project_read.rs` need the
development database). The real-`git` tests are
`crates/forge-cli/tests/smart_http_e2e.rs` (M1 phase 9 MR3; real `git`,
the development database). `dispatch_tests::forge_web_runs_git_only_through_smart_http_api`
fails if forge-web builds git commands itself, if a file other than
`routes/git.rs` / `git_stream.rs` uses forge-git, or if a git route reads a
tail.
