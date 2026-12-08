// The stand-in backend and the browser harness of the agent marketplace
// journeys (plan 16 §11.4 P3): the catalog with a base, a community part
// and a part that widens permissions, the builder's preview and ZIP, the
// caller's own models (save, versions, archive, apply) and the part authoring
// routes. Stateful (a saved model appears in the list); every unsafe request
// must carry the CSRF header. The shapes are those of tests/agent-models.test.tsx
// and tests/part-authoring.test.tsx (keep them in step). Synthetic data only.
//
//   npm run build && node scripts/journey-builder.mjs
//   npm run build && node scripts/journey-part-authoring.mjs
//
// Fails on: a CSP violation, a console error, a page error, an axe violation
// (every WCAG 2.2 AA rule, colour contrast included), a request the fake does
// not expect, or a step not reaching its screen.
import { existsSync, mkdirSync } from 'node:fs';
import { join } from 'node:path';

import axe from 'axe-core';
import { chromium } from 'playwright';

import { dist, listen, sendError, sendJson, shellCsp, standIn } from './standin.mjs';

export const CSRF = 'b'.repeat(64);
const COOKIE = 'gs_journey=1';
const user = { id: 5, username: 'taro', display_name: 'Taro Yamada', is_admin: false, admin_from_idp: false };
export const DIGEST = `sha256:${'ab'.repeat(32)}`;

function version(over) {
  const slug = over.slug;
  const v = over.version ?? '1.0.0';
  return {
    capabilities: [],
    channel: 'stable',
    ci_pipeline_id: 900,
    tier: 'official',
    owner_user_id: null,
    owner_username: null,
    created_at: '2026-11-20T01:02:03Z',
    digest: `sha256:${'d'.repeat(64)}`,
    key_id: 'k1',
    kind: 'skill',
    manifest: {},
    published_by: 9,
    revoked_at: null,
    revoked_by: null,
    revoked_reason: null,
    signature: 'c2ln',
    source_project_id: 50,
    source_sha: 'e'.repeat(40),
    state: 'published',
    tag: `${slug}/v${v}`,
    version: v,
    ...over,
  };
}

const BASE_MANIFEST = {
  slug: 'std-base',
  kind: 'base',
  version: '1.0.0',
  adapter: 'claude-code-v2@^2',
  parts: ['notes-rule@^1', 'review-skill@^1', 'rust-reviewer@^1'],
  slots: [
    { name: 'notes', kind: 'rule', default: 'notes-rule', optional: true },
    { name: 'reviewer', kind: 'agent', default: 'rust-reviewer', optional: false },
  ],
};

const part = (slug, kind, over = {}) => ({ deprecated: false, kind, slug, latest: version({ slug, kind, ...over }) });

const COMMUNITY = { channel: 'beta', tier: 'community', owner_user_id: 5, owner_username: 'taro', ci_pipeline_id: null };

const PREVIEW = {
  files: [
    { path: '.claude/agents/strict-reviewer.md', bytes: 120 },
    { path: '.gitstation/agent.lock.json', bytes: 800 },
  ],
  lock: '{}',
  lock_digest: DIGEST,
  parts: [
    { slug: 'claude-code-v2', kind: 'adapter', version: '2.1.0', channel: 'stable', capabilities: [] },
    { slug: 'review-skill', kind: 'skill', version: '1.2.0', channel: 'stable', capabilities: [] },
    { slug: '@taro/strict-reviewer', kind: 'agent', version: '1.0.0', channel: 'beta', capabilities: [] },
    { slug: 'fmt-hook', kind: 'hook', version: '0.2.0', channel: 'stable', capabilities: ['exec', 'permissions'] },
  ],
  selection: [
    { slug: 'claude-code-v2', version: '2.1.0', selected_by: 'base', reason: null },
    { slug: 'review-skill', version: '1.2.0', selected_by: 'base', reason: null },
    { slug: '@taro/strict-reviewer', version: '1.0.0', selected_by: 'user', reason: 'slot=reviewer' },
    { slug: 'fmt-hook', version: '0.2.0', selected_by: 'user', reason: null },
  ],
};

const SKILL = '---\nname: notes\ndescription: Keep notes short\n---\n# Notes\n\nWrite less.\n';

export function agentBackend() {
  const unexpected = [];
  const parts = [
    part('std-base', 'base', { manifest: BASE_MANIFEST }),
    part('claude-code-v2', 'adapter', { version: '2.1.0' }),
    part('review-skill', 'skill', { version: '1.2.0' }),
    part('rust-reviewer', 'agent'),
    part('@taro/strict-reviewer', 'agent', COMMUNITY),
    part('notes-rule', 'rule'),
    part('fmt-hook', 'hook', { version: '0.2.0', capabilities: ['exec', 'permissions'] }),
  ];
  const models = [];
  const versions = new Map();
  let authored = null;
  const handle = (req, res, url, body) => {
    const path = url.pathname;
    const key = `${req.method} ${path}`;
    if (!(req.headers.cookie ?? '').includes(COOKIE)) return sendError(res, 401, 'Sign-in is required.', 'req-401'), true;
    if (req.method !== 'GET' && req.headers['x-gitstation-csrf'] !== CSRF) {
      return sendError(res, 403, 'The request was rejected.', 'req-csrf'), true;
    }
    const input = body === '' ? null : JSON.parse(body);
    if (key === 'GET /api/v1/session') {
      return sendJson(res, 200, {
        absolute_expires_at: '2026-11-02T00:00:00Z',
        idle_expires_at: '2026-11-01T04:00:00Z',
        public_id: '0123456789abcdef',
        csrf_token: CSRF,
        user,
      }), true;
    }
    if (key === 'GET /api/v1/user/notifications/unread-count') return sendJson(res, 200, { count: 0, capped: false }), true;
    if (key === 'GET /api/v1/user/merge-requests/counts') {
      const zero = { count: 0, capped: false, truncated: false };
      return sendJson(res, 200, { authored: zero, approvable: zero, attention: zero }), true;
    }
    if (key === 'GET /api/v1/user/org-profile') return sendJson(res, 200, { user_id: 5, org: null }), true;
    // The catalog asks for the publishing group's role (a Developer: no publish button).
    if (key === 'GET /api/v1/projects/50') {
      return sendJson(res, 200, {
        id: 50,
        namespace_id: 51,
        path: 'acme/agent-parts',
        name: 'agent-parts',
        display_name: 'Agent parts',
        description: '',
        visibility: 'internal',
        created_at: '2026-10-01T00:00:00Z',
        role: 'reporter',
      }), true;
    }
    if (key === 'GET /api/v1/groups/3') {
      return sendJson(res, 200, {
        id: 3,
        namespace_id: 30,
        parent_id: null,
        path: 'acme',
        name: 'acme',
        display_name: 'Acme Plant',
        description: '',
        created_at: '2026-09-01T00:00:00Z',
        role: 'developer',
        visibility: 'internal',
        effective_visibility: 'internal',
        pass_through: false,
      }), true;
    }
    if (key === 'GET /api/v1/agent-parts') {
      const kind = url.searchParams.get('kind');
      const all = authored === null ? parts : [...parts, { deprecated: false, kind: 'skill', slug: '@taro/notes', latest: authored }];
      return sendJson(res, 200, { parts: all.filter((p) => kind === null || p.kind === kind) }), true;
    }
    if (key === 'GET /api/v1/agent-parts/std-base/versions/1.0.0') {
      return sendJson(res, 200, { version: parts[0].latest, files: [] }), true;
    }
    if (key === 'POST /api/v1/agent-builder/preview') return sendJson(res, 200, PREVIEW), true;
    if (key === 'POST /api/v1/agent-builder/export.zip') {
      res.writeHead(200, {
        'Content-Type': 'application/zip',
        'Content-Disposition': 'attachment; filename="agent-config-abababababab.zip"',
        'Cache-Control': 'private, no-store',
      });
      res.end(Buffer.from([80, 75, 5, 6, ...new Array(18).fill(0)]));
      return true;
    }
    if (key === 'GET /api/v1/user/agent-models') return sendJson(res, 200, { models }), true;
    if (key === 'POST /api/v1/user/agent-models') {
      const id = models.length + 1;
      const at = '2026-12-08T01:00:00Z';
      models.unshift({ id, name: input.name, archived_at: null, created_at: at, latest_version: 1, latest_lock_digest: DIGEST, latest_saved_at: at });
      versions.set(id, [{ model_id: id, version: 1, created_at: at, lock_digest: DIGEST, selection: PREVIEW.selection, source: input.source }]);
      return sendJson(res, 201, { model_id: id, version: 1, lock_digest: DIGEST }), true;
    }
    const m = path.match(/^\/api\/v1\/user\/agent-models\/(\d+)(\/.*)?$/);
    if (m) {
      const id = Number(m[1]);
      const model = models.find((x) => x.id === id);
      if (model === undefined) return sendError(res, 404, 'Not found.', 'req-404'), true;
      const rest = m[2] ?? '';
      if (req.method === 'GET' && rest === '/versions') return sendJson(res, 200, { versions: versions.get(id) ?? [] }), true;
      if (req.method === 'POST' && rest === '/archive') {
        const now = model.archived_at === null;
        model.archived_at ??= '2026-12-08T02:00:00Z';
        return sendJson(res, 200, { model_id: id, archived_now: now }), true;
      }
      if (req.method === 'POST' && /^\/versions\/\d+\/apply$/.test(rest)) {
        if (input?.project_id !== 7) return sendError(res, 404, 'Not found.', 'req-404-p'), true;
        return sendJson(res, 201, {
          branch: 'agent-builder/abababababab',
          commit_sha: 'c'.repeat(40),
          merge_request: { iid: 12 },
          merge_request_error: null,
          preview: { base_sha: 'a'.repeat(40), changes: [], lock: '{}', lock_digest: DIGEST, parts: [], target_branch: 'main' },
        }), true;
      }
    }
    if (key === 'GET /api/v1/namespaces/resolve') {
      if (url.searchParams.get('path') === 'acme') {
        return sendJson(res, 200, { canonical_path: 'acme', kind: 'group', moved: false, namespace_id: 30, group_id: 3 }), true;
      }
      if (url.searchParams.get('path') === 'acme/forge-web') {
        return sendJson(res, 200, { canonical_path: 'acme/forge-web', kind: 'project', moved: false, namespace_id: 11, project_id: 7 }), true;
      }
      return sendError(res, 404, 'Not found.', 'req-404-r'), true;
    }
    // Part authoring (plan 16 §11.2 P1).
    if (key === 'POST /api/v1/community-parts/drafts/check') {
      const ok = !/push --force/.test(input.body);
      return sendJson(res, 200, {
        slug: `@taro/${input.name}`,
        publishable: ok,
        digest: ok ? `sha256:${'0'.repeat(64)}` : null,
        files: [
          { path: 'part.toml', content: `slug = "@taro/${input.name}"\n` },
          { path: `.claude/skills/${input.name}/SKILL.md`, content: SKILL },
        ],
        problems: ok
          ? []
          : [{ error_code: 'FG-AGENT-0018', reason: 'community_destructive_instruction', subject: 'force_push line 1', message: 'A community part cannot carry this.' }],
      }), true;
    }
    if (key === 'GET /api/v1/community-parts/taro/notes') {
      if (authored === null) return sendError(res, 404, 'Not found.', 'req-404-n'), true;
      return sendJson(res, 200, { slug: '@taro/notes', versions: [authored] }), true;
    }
    if (key === 'GET /api/v1/community-parts/taro/notes/versions/1.0.0' && authored !== null) {
      return sendJson(res, 200, { version: authored, files: [{ path: '.claude/skills/notes/SKILL.md', mode: '100644', size: SKILL.length }] }), true;
    }
    if (key === 'POST /api/v1/community-parts/taro/notes/author') {
      authored = version({ slug: '@taro/notes', kind: input.kind, version: input.version, ...COMMUNITY, source_project_id: 77, tag: `notes/v${input.version}` });
      return sendJson(res, 201, {
        version: { version: authored, files: [] },
        project_path: 'taro/agent-parts',
        project_id: 77,
        commit: 'a'.repeat(40),
        tag: `notes/v${input.version}`,
        repository_created: true,
        resumed: false,
      }), true;
    }
    unexpected.push(key);
    return sendError(res, 500, 'Unexpected test request.', 'req-unexpected'), true;
  };
  return { handle, unexpected, models };
}

/** Runs `steps(page, base, tools)` in Chromium against the fake. */
export async function runJourney(name, steps) {
  if (!existsSync(join(dist, 'index.html'))) {
    console.error(`${name}: web/dist is missing (npm run build first)`);
    process.exit(1);
  }
  const shots = process.env.SHOTS;
  if (shots) mkdirSync(shots, { recursive: true });
  const fake = agentBackend();
  const server = standIn(shellCsp(), fake.handle);
  const base = await listen(server);
  const browser = await chromium.launch();
  const problems = [];
  const log = (m) => console.log(`${name}: ${m}`);
  try {
    // Reduced motion: axe reads colours after the transitions, not halfway through one.
    const context = await browser.newContext({
      locale: 'en-US',
      viewport: { width: 1100, height: 800 },
      acceptDownloads: true,
      reducedMotion: 'reduce',
    });
    await context.addCookies([{ name: 'gs_journey', value: '1', url: base }]);
    await context.addInitScript({ content: axe.source });
    const page = await context.newPage();
    page.on('console', (msg) => {
      // The browser logs every 4xx as a console error; the journeys cause a 404 on purpose.
      if (/Failed to load resource: the server responded with a status of (404)/.test(msg.text())) return;
      if (msg.type() === 'error' || /Content Security Policy/i.test(msg.text())) problems.push(`console ${msg.type()}: ${msg.text()}`);
    });
    page.on('pageerror', (err) => problems.push(`page error: ${err.message}`));
    await page.exposeFunction('__cspViolation', (v) => problems.push(`CSP violation: ${v}`));
    await page.addInitScript(() => {
      document.addEventListener('securitypolicyviolation', (e) => {
        window.__cspViolation(`${e.violatedDirective} ${e.blockedURI}`);
      });
    });
    const check = async (step) => {
      const found = await page.evaluate(async () => {
        const result = await window.axe.run(document, {
          runOnly: { type: 'tag', values: ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'] },
        });
        return result.violations.map((v) => `${v.id}: ${v.help} (${v.nodes.map((n) => n.target.join(' ')).join(', ')})`);
      });
      for (const v of found) problems.push(`axe [${step}]: ${v}`);
      if (shots) await page.screenshot({ path: join(shots, `${step}.png`), fullPage: true });
      log(`${step}: axe ${found.length === 0 ? 'clean' : `${found.length} violation(s)`}`);
    };
    const noSideScroll = async (step) => {
      const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
      if (overflow > 0) problems.push(`${step}: the page scrolls sideways by ${overflow}px`);
    };
    await steps(page, base, { check, problems, noSideScroll, log });
  } catch (e) {
    problems.push(`step failed: ${e instanceof Error ? e.message.split('\n').slice(0, 3).join(' | ') : String(e)}`);
  } finally {
    await browser.close();
    server.close();
  }
  for (const u of fake.unexpected) problems.push(`unexpected request (add it to scripts/journey-agent-fake.mjs): ${u}`);
  if (problems.length > 0) {
    for (const p of problems) console.error(`${name}: ${p}`);
    process.exit(1);
  }
  console.log(`${name}: ok (no CSP violations, console errors, page errors or axe violations)`);
}
