// A route table over `fetch` for the page tests (the same idea as MSW, with
// no dependency: ADR-0022 §1 names MSW for the request layer; every test here
// goes through the real client, so the requests are the real ones).
//
//   const server = mockServer({ 'GET /api/v1/session': () => json(200, SESSION) });
//   await renderApp({ fetch: server.fetch });
//   expect(server.unmatched).toEqual([]);
import { json } from './render';

export interface Call {
  method: string;
  path: string;
  query: URLSearchParams;
  headers: Headers;
  body: unknown;
}

export type Handler = (call: Call) => Response | Promise<Response>;

/** The merge request counts the sidebar's "My work" badge reads on every
 * page outside a project or group (plan 15 MR 7). */
export const MR_COUNTS_PATH = '/api/v1/user/merge-requests/counts';
/** The caller's activity: Home's "recent updates" and /-/activity (plan 15 MR 9). */
export const ACTIVITY_PATH = '/api/v1/user/activity';
/** The caller's org claims snapshot. */
export const ORG_PROFILE_PATH = '/api/v1/user/org-profile';
/** The caller's delegation of approvals (ADR-0038 §3.5). */
export const DELEGATION_PATH = '/api/v1/user/approval-delegation';
export const MR_COUNTS_ZERO = {
  authored: { count: 0, capped: false, truncated: false },
  approvable: { count: 0, capped: false, truncated: false },
  attention: { count: 0, capped: false, truncated: false },
};

/** Answered when a test's table has no route of its own for them: the
 * requests a page makes as a side effect of its frame, not of its content. */
/** An empty `GET …/org-bindings` answer (nothing bound; the caller may not change it). */
export const NO_ORG_BINDINGS = {
  bindings: [],
  members: [],
  members_truncated: false,
  members_limited: true,
  viewer: { can_manage: false },
};

const defaults: Record<string, Handler> = {
  [`GET ${MR_COUNTS_PATH}`]: () => json(200, MR_COUNTS_ZERO),
  // Home's "recent updates" (plan 15 MR 9).
  [`GET ${ACTIVITY_PATH}`]: () => json(200, { events: [], next_before: null, truncated: false }),
  // The caller's org claims snapshot (the user menu, the account page;
  // ADR-0021 amendment 2026-11-20): none unless a test gives one.
  [`GET ${ORG_PROFILE_PATH}`]: () => json(200, { user_id: 1, org: null }),
  // ADR-0038 §3 (step C): the account page's delegation, the project
  // settings' deploy approvers and the MR panel's "who can approve" (none).
  [`GET ${DELEGATION_PATH}`]: () => json(200, { mine: null, to_me: [] }),
  'GET /api/v1/projects/7/deploy/approvers': () => json(200, { environments: [] }),
  // Plan 17 P17-7b: the deployments screen asks whether AI assets are on
  // (off unless a test says so: no link to the releases screen).
  'GET /api/v1/projects/7/ai-assets': () =>
    json(200, {
      project_id: 7,
      enabled: false,
      changed_by: null,
      changed_at: null,
      viewer: { can_change: false },
    }),
  // The access-token page's gstn downloads (none unless a test gives some).
  'GET /api/v1/clients': () => json(200, { items: [] }),
  'GET /api/v1/projects/7/merge-requests/3/approvals': () =>
    json(200, {
      iid: 3,
      head_sha: 'b'.repeat(40),
      target_branch: 'main',
      approvals: [],
      rules: [],
      codeowners: [],
      config_change_approved: null,
      blocked_by: [],
      conflict: false,
      eligible: [],
    }),
  // M5 L5-6: the merge request screen's AI first pass (off, none: no section).
  'GET /api/v1/projects/7/merge-requests/3/ai-review': () =>
    json(200, {
      iid: 3,
      mode: 'off',
      head_sha: null,
      check: null,
      can_feedback: false,
      advice: {
        state: 'none',
        label: 'AI の助言（提案） / AI advice (suggestion)',
        note: 'AI の助言は今ありません',
        stale: false,
        head_sha: null,
        summary: null,
        findings: [],
        deep_review: null,
        degraded: null,
        input_class: null,
        advice_id: null,
        model: null,
        prompt_version: null,
        created_at: null,
        my_feedback: [],
      },
    }),
  // ADR-0038 §2: the members screen's org bindings (none unless a test
  // gives some) of the usual project and group.
  // Plan 16 §11.4 P3: the project's agent settings read the caller's own
  // models ("Apply from My models"): none unless a test gives some.
  'GET /api/v1/user/agent-models': () => json(200, { models: [] }),
  // Plan 16 §11.5 P4: community parts allowed (the default; never changed).
  'GET /api/v1/agent-community-policy': () =>
    json(200, { forbidden: false, changed: null, published_community_versions: 0, updated: false }),
  'GET /api/v1/projects/7/org-bindings': () => json(200, NO_ORG_BINDINGS),
  'GET /api/v1/groups/3/org-bindings': () => json(200, NO_ORG_BINDINGS),
};

export function mockServer(routes: Record<string, Handler>) {
  const calls: Call[] = [];
  const unmatched: string[] = [];
  const fetch = async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
    const req = input instanceof Request ? input : new Request(input, init);
    const url = new URL(req.url);
    let body: unknown = null;
    if (req.method !== 'GET' && req.method !== 'HEAD') {
      const text = await req.clone().text();
      body = text === '' ? null : (JSON.parse(text) as unknown);
    }
    const call: Call = {
      method: req.method,
      path: url.pathname,
      query: url.searchParams,
      headers: req.headers,
      body,
    };
    calls.push(call);
    const handler = routes[`${req.method} ${url.pathname}`] ?? defaults[`${req.method} ${url.pathname}`];
    if (handler === undefined) {
      unmatched.push(`${req.method} ${url.pathname}`);
      return json(500, {
        error_code: 'FG-TEST-0000',
        user_message: 'unmatched test request',
        request_id: 'req-unmatched',
      });
    }
    return handler(call);
  };
  return {
    fetch,
    calls,
    unmatched,
    /** The recorded calls of one route. */
    to: (method: string, path: string) => calls.filter((c) => c.method === method && c.path === path),
  };
}

export const page = (items: unknown[], extra: { has_more?: boolean; next_cursor?: string | null } = {}) =>
  json(200, { items, has_more: false, next_cursor: null, ...extra });

export const apiError = (status: number, user_message: string, request_id: string, code = 'FG-X-0001') =>
  json(status, { error_code: code, user_message, request_id });

export const SESSION = {
  absolute_expires_at: '2026-11-02T00:00:00Z',
  idle_expires_at: '2026-11-01T04:00:00Z',
  public_id: '0123456789abcdef',
  csrf_token: 'c'.repeat(64),
  user: { id: 5, username: 'taro', display_name: '山田 太郎', is_admin: false, admin_from_idp: false },
};

export const PROJECT = {
  id: 7,
  namespace_id: 11,
  path: 'acme/forge-web',
  name: 'forge-web',
  display_name: 'Forge Web',
  description: 'The web UI',
  visibility: 'internal',
  created_at: '2026-10-01T00:00:00Z',
  role: 'developer',
};

export const GROUP = {
  id: 3,
  namespace_id: 30,
  parent_id: null,
  path: 'acme',
  name: 'acme',
  display_name: 'Acme Plant',
  description: 'The plant group',
  created_at: '2026-09-01T00:00:00Z',
  role: 'owner',
  visibility: 'internal',
  effective_visibility: 'internal',
  pass_through: false,
};

export const LISTED_GROUP = {
  id: 3,
  namespace_id: 30,
  path: 'acme',
  name: 'acme',
  display_name: 'Acme Plant',
  description: 'The plant group',
  created_at: '2026-09-01T00:00:00Z',
  role: 'owner',
  visibility: 'internal',
  effective_visibility: 'internal',
  pass_through: false,
};

export const RESOLVE_PROJECT = {
  canonical_path: 'acme/forge-web',
  kind: 'project',
  moved: false,
  namespace_id: 11,
  project_id: 7,
};

export const RESOLVE_GROUP = {
  canonical_path: 'acme',
  kind: 'group',
  moved: false,
  namespace_id: 30,
  group_id: 3,
};

export const REFS_EMPTY = { default_branch: null, refs: [], truncated: false };
export const REFS_FILLED = {
  default_branch: 'main',
  truncated: false,
  refs: [
    { name: 'main', full_name: 'refs/heads/main', type: 'branch', target: 'a'.repeat(40), commit: 'a'.repeat(40) },
    { name: 'dev', full_name: 'refs/heads/dev', type: 'branch', target: 'b'.repeat(40), commit: 'b'.repeat(40) },
    { name: 'v1', full_name: 'refs/tags/v1', type: 'tag', target: 'a'.repeat(40), commit: 'a'.repeat(40) },
  ],
};

/** The unread count the header's bell polls on every signed-in page. */
export const BELL_PATH = '/api/v1/user/notifications/unread-count';

/** The paths a test asked for, the bell's poll and the sidebar's counts left out. */
export const askedPaths = (calls: Call[]) =>
  calls.map((c) => c.path).filter((p) => p !== BELL_PATH && p !== MR_COUNTS_PATH);

/** The routes every signed-in page needs; spread into a test's table (the
 * header's notification bell polls the unread count, M3 U4). */
export const signedIn = (): Record<string, Handler> => ({
  'GET /api/v1/session': () => json(200, SESSION),
  'GET /api/v1/user/notifications/unread-count': () => json(200, { count: 0, capped: false }),
});

/** An administrator: the only one shown "create group" (plan 15 §6-1). */
export const ADMIN_SESSION = { ...SESSION, user: { ...SESSION.user, is_admin: true } };
export const signedInAdmin = (): Record<string, Handler> => ({
  ...signedIn(),
  'GET /api/v1/session': () => json(200, ADMIN_SESSION),
});
