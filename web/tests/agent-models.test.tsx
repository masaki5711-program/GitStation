// Plan 16 §11.4 P3 (B6): the marketplace builder (/-/marketplace/-/builder),
// My models (/-/marketplace/-/models), "Apply from My models" in the
// project's agent settings and the 「公式 / 未審査」 marks. The named tests:
// - the builder sends the base, the slot swaps (an emptied optional slot is
//   null) and the additions; the build shows 未審査 parts with the warning
//   that their MR never auto-merges, the permission widening, the diff from
//   the base, and nothing is saved, downloaded or applied before a check;
// - save (a new model / the next version with the compare-and-swap), the
//   ZIP and apply-to-a-project send what the API expects, and a refusal
//   shows the server's user_message and request id;
// - My models lists archived models apart, archives only after a confirm;
// - every screen has its loading, empty and error states and passes axe.
import axe from 'axe-core';
import { fireEvent, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

import {
  normalizeSource,
  parseBaseSpec,
  parseSource,
  requireSlug,
  sourceKey,
  splitArchived,
  splitPinned,
  zipName,
} from '../src/api/agentModels';
import { CATALOG, marketRoutes, summary, version } from './marketplace-fixtures';
import { apiError, mockServer, PROJECT, REFS_FILLED, RESOLVE_PROJECT, SESSION, signedIn, type Handler } from './mock';
import { json, renderApp } from './render';

/** The downloads the page started (the `<a download>` it clicked). */
const downloads: { name: string; href: string }[] = [];

async function violations(root: HTMLElement): Promise<string[]> {
  const result = await axe.run(root, {
    runOnly: { type: 'tag', values: ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'] },
    rules: { 'color-contrast': { enabled: false }, region: { enabled: false } },
  });
  return result.violations.map((v) => `${v.id}: ${v.help} (${v.nodes.map((n) => n.target.join(' ')).join(', ')})`);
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

const PARTS = [
  summary({ slug: 'std-base', kind: 'base' }, { version: '1.0.0', manifest: BASE_MANIFEST }),
  summary({ slug: 'claude-code-v2', kind: 'adapter' }, { version: '2.1.0' }),
  summary({ slug: 'review-skill' }, { version: '1.2.0' }),
  summary({ slug: 'rust-reviewer', kind: 'agent' }, { version: '1.0.0' }),
  summary(
    { slug: '@taro/strict-reviewer', kind: 'agent' },
    { version: '1.0.0', channel: 'beta', tier: 'community', owner_user_id: 5, owner_username: 'taro', ci_pipeline_id: null },
  ),
  summary({ slug: 'notes-rule', kind: 'rule' }, { version: '1.0.0' }),
  summary({ slug: 'fmt-hook', kind: 'hook' }, { version: '0.2.0', capabilities: ['exec', 'permissions'] }),
];

const BASE_DETAIL = { version: version({ slug: 'std-base', kind: 'base', version: '1.0.0', manifest: BASE_MANIFEST }), files: [] };

const DIGEST = `sha256:${'ab'.repeat(32)}`;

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

const SOURCE = {
  base: 'std-base@1.0.0',
  overrides: { notes: null, reviewer: '@taro/strict-reviewer' },
  additions: ['fmt-hook'],
};

const MODEL = {
  id: 1,
  name: 'My reviewer',
  archived_at: null,
  created_at: '2026-12-01T00:00:00Z',
  latest_version: 3,
  latest_lock_digest: DIGEST,
  latest_saved_at: '2026-12-02T00:00:00Z',
};
const OLD_MODEL = {
  ...MODEL,
  id: 2,
  name: 'Old model',
  latest_version: 1,
  archived_at: '2026-12-03T00:00:00Z',
};
const VERSIONS = [3, 2, 1].map((v) => ({
  model_id: 1,
  version: v,
  created_at: `2026-12-0${String(v)}T00:00:00Z`,
  lock_digest: DIGEST,
  selection: [],
  source: v === 2 ? SOURCE : { base: 'std-base@1.0.0' },
}));

function routes(over: Record<string, Handler> = {}): Record<string, Handler> {
  return marketRoutes('developer', {
    'GET /api/v1/agent-parts': () => json(200, { parts: PARTS }),
    'GET /api/v1/agent-parts/std-base/versions/1.0.0': () => json(200, BASE_DETAIL),
    'POST /api/v1/agent-builder/preview': () => json(200, PREVIEW),
    ...over,
  });
}

async function openBuilder(over: Record<string, Handler> = {}, path = '/-/marketplace/-/builder') {
  const server = mockServer(routes(over));
  const view = await renderApp({ fetch: server.fetch, path, lang: 'ja' });
  await screen.findByRole('heading', { level: 1, name: 'エージェントを組み立てる' });
  return { server, ...view };
}

/** Choose the base, swap the reviewer, empty the notes slot, add fmt-hook. */
async function compose() {
  fireEvent.click(await screen.findByRole('radio', { name: /std-base/ }));
  const reviewer = await screen.findByLabelText('枠 reviewer（エージェント）');
  fireEvent.change(reviewer, { target: { value: '@taro/strict-reviewer' } });
  fireEvent.change(screen.getByLabelText('枠 notes（規則）'), { target: { value: '-' } });
  fireEvent.change(screen.getByLabelText('足す部品'), { target: { value: 'fmt-hook' } });
  fireEvent.click(screen.getByRole('button', { name: '足す' }));
}

beforeEach(() => {
  downloads.length = 0;
  // jsdom has no object URLs and no navigation: record the click instead.
  Object.defineProperty(URL, 'createObjectURL', { value: vi.fn(() => 'blob:zip-1'), configurable: true });
  Object.defineProperty(URL, 'revokeObjectURL', { value: vi.fn(), configurable: true });
  vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(function (this: HTMLAnchorElement) {
    downloads.push({ name: this.download, href: this.getAttribute('href') ?? '' });
  });
  return () => {
    vi.restoreAllMocks();
  };
});

describe('agent model helpers', () => {
  it('reads a saved source and a base spec defensively and keys a source by its content', () => {
    expect(parseSource(SOURCE)).toEqual(SOURCE);
    expect(parseSource({ selection: [{ slug: 'a', version: '1.0.0' }, { slug: 2 }] })).toEqual({
      selection: [{ slug: 'a', version: '1.0.0' }],
    });
    expect(parseSource('x')).toBeNull();
    expect(parseSource({})).toBeNull();
    expect(normalizeSource({ base: 'b@1.0.0', overrides: {}, additions: [] })).toEqual({ base: 'b@1.0.0' });
    expect(sourceKey({ base: 'b@1.0.0', overrides: { y: null, x: 'p' }, additions: ['k', 'j'] })).toBe(
      sourceKey({ base: 'b@1.0.0', overrides: { x: 'p', y: null }, additions: ['j', 'k'] }),
    );
    expect(sourceKey({ base: 'b@1.0.0' })).not.toBe(sourceKey({ base: 'b@1.0.0', additions: ['k'] }));
    expect(parseBaseSpec(BASE_MANIFEST)?.slots.map((s) => [s.name, s.default, s.optional])).toEqual([
      ['notes', 'notes-rule', true],
      ['reviewer', 'rust-reviewer', false],
    ]);
    expect(parseBaseSpec({ slug: 'old-base' })).toBeNull();
    expect(splitPinned('@taro/x@1.2.0')).toEqual({ slug: '@taro/x', version: '1.2.0' });
    expect(splitPinned('nover')).toBeNull();
    expect(requireSlug('@taro/x@^1')).toBe('@taro/x');
    expect(requireSlug('rust-reviewer@^1')).toBe('rust-reviewer');
    expect(zipName(DIGEST)).toBe('agent-config-abababababab.zip');
    expect(splitArchived([MODEL, OLD_MODEL])).toEqual({ active: [MODEL], archived: [OLD_MODEL] });
  });
});

describe('the builder', () => {
  it('sends the base, the swaps and the additions; the build shows tiers, warnings and the diff', async () => {
    const { server } = await openBuilder();
    // Nothing chosen yet: the one line says what to press.
    expect((await screen.findAllByText('まず「1. ベースを選ぶ」でベースを選んでください。')).length).toBeGreaterThan(0);
    await compose();
    // The fixed parts and every slot candidate carry their tier in words.
    const fixed = screen.getByRole('list', { name: 'ベースに入っている部品（入れ替えない）' });
    expect(within(fixed).getByText('claude-code-v2@^2')).toBeTruthy();
    expect(within(fixed).getByText('review-skill@^1')).toBeTruthy();
    expect(within(fixed).queryByText('rust-reviewer@^1')).toBeNull();
    expect(screen.getByRole('option', { name: '@taro/strict-reviewer · 1.0.0 · 未審査' })).toBeTruthy();
    expect(screen.getByText('保存・ZIP・適用の前に「確かめる」を押してください（何も書きません）。')).toBeTruthy();
    expect(screen.queryByRole('heading', { name: '4. 保存・ダウンロード・適用' })).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: '確かめる' }));
    const heading = await screen.findByRole('heading', { name: '組み立ての結果' });
    await waitFor(() => {
      expect(document.activeElement).toBe(heading);
    });
    expect(server.to('POST', '/api/v1/agent-builder/preview')[0]?.body).toEqual({ source: SOURCE });
    expect(screen.getByText('部品 4 個、ファイル 2 個になります。')).toBeTruthy();
    expect(screen.getByText(/未審査の部品が入っています（@taro\/strict-reviewer）。/)).toBeTruthy();
    expect(screen.getByText('fmt-hook は権限の設定を広げます。MR のレビューで確かめてください。')).toBeTruthy();
    const diff = screen.getByRole('list', { name: 'ベースからの変更' });
    expect(within(diff).getByText('@taro/strict-reviewer@1.0.0')).toBeTruthy();
    expect(within(diff).getByText('fmt-hook@0.2.0')).toBeTruthy();
    expect(within(diff).getByText('枠 notes')).toBeTruthy();
    // 公式 / 未審査 beside every built part.
    const built = heading.closest('section');
    expect(built).not.toBeNull();
    if (built !== null) {
      expect(within(built).getAllByText('未審査').length).toBeGreaterThan(0);
      expect(within(built).getAllByText('公式').length).toBeGreaterThan(0);
    }
    // Apply needs a saved version first.
    expect(screen.getByText('プロジェクトに適用するには、先にこの組み立てをマイモデルに保存してください。')).toBeTruthy();
    // Nothing was written by checking.
    expect(server.to('POST', '/api/v1/user/agent-models')).toHaveLength(0);
    expect(await violations(document.body)).toEqual([]);
    // A change makes the build stale again.
    fireEvent.change(screen.getByLabelText('枠 reviewer（エージェント）'), { target: { value: '' } });
    expect(screen.queryByRole('heading', { name: '組み立ての結果' })).toBeNull();
  });

  it('saves a new model, downloads the ZIP and applies the saved version to a project', async () => {
    const { server } = await openBuilder({
      'POST /api/v1/user/agent-models': () => json(201, { model_id: 9, version: 1, lock_digest: DIGEST }),
      'POST /api/v1/agent-builder/export.zip': () =>
        new Response(new Uint8Array([80, 75, 3, 4]), { status: 200, headers: { 'content-type': 'application/zip' } }),
      'GET /api/v1/namespaces/resolve': (c) => {
        expect(c.query.get('path')).toBe('acme/forge-web');
        return json(200, RESOLVE_PROJECT);
      },
      'POST /api/v1/user/agent-models/9/versions/1/apply': () =>
        json(201, {
          branch: 'agent-builder/abab',
          commit_sha: 'c'.repeat(40),
          merge_request: { iid: 12 },
          merge_request_error: null,
          preview: {},
        }),
    });
    await compose();
    fireEvent.click(screen.getByRole('button', { name: '確かめる' }));
    await screen.findByRole('heading', { name: '組み立ての結果' });

    // The name is checked before asking.
    fireEvent.click(screen.getByRole('button', { name: '新しいマイモデルとして保存' }));
    expect((await screen.findAllByText('モデルの名前を入れてください。')).length).toBeGreaterThan(0);
    expect(server.to('POST', '/api/v1/user/agent-models')).toHaveLength(0);
    fireEvent.change(screen.getByLabelText('モデルの名前'), { target: { value: 'My reviewer' } });
    fireEvent.click(screen.getByRole('button', { name: '新しいマイモデルとして保存' }));
    expect(await screen.findByText('「My reviewer」の版 1 を保存しました。')).toBeTruthy();
    const save = server.to('POST', '/api/v1/user/agent-models')[0];
    expect(save?.body).toEqual({ name: 'My reviewer', source: SOURCE });
    expect(save?.headers.get('X-GitStation-CSRF')).toBe(SESSION.csrf_token);
    // Saved: the next save is a new version of it.
    expect(screen.getByRole('button', { name: '「My reviewer」の版 2 として保存' })).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'ZIP をダウンロード' }));
    await waitFor(() => {
      expect(downloads).toEqual([{ name: 'agent-config-abababababab.zip', href: 'blob:zip-1' }]);
    });
    expect(server.to('POST', '/api/v1/agent-builder/export.zip')[0]?.body).toEqual({ source: SOURCE });
    expect(await screen.findByText('agent-config-abababababab.zip をダウンロードしました。')).toBeTruthy();

    fireEvent.change(screen.getByLabelText('プロジェクトのパス'), { target: { value: '/acme/forge-web/' } });
    fireEvent.click(screen.getByRole('button', { name: 'MR を作る' }));
    expect(await screen.findByText('acme/forge-web に MR !12 を作りました。人の承認を待ちます。')).toBeTruthy();
    expect(server.to('POST', '/api/v1/user/agent-models/9/versions/1/apply')[0]?.body).toEqual({ project_id: 7 });
    expect(screen.getByRole('link', { name: 'MR !12 を開く' }).getAttribute('href')).toBe('/acme/forge-web/-/pull/12');
  });

  it('opens a saved version and saves the next one with the version it saw; a conflict shows the server message', async () => {
    const { server } = await openBuilder(
      {
        'GET /api/v1/user/agent-models': () => json(200, { models: [MODEL, OLD_MODEL] }),
        'GET /api/v1/user/agent-models/1/versions': () => json(200, { versions: VERSIONS }),
        'POST /api/v1/user/agent-models/1/versions': () =>
          apiError(409, '先に別の保存がありました。開き直してください。', 'req-cas-1', 'FG-AGENT-0023'),
      },
      '/-/marketplace/-/builder?model=1&version=2',
    );
    expect(await screen.findByText('マイモデル「My reviewer」の版 2 を開いています。')).toBeTruthy();
    // The saved choice is back on screen.
    expect(await screen.findByLabelText<HTMLSelectElement>('枠 reviewer（エージェント）')).toBeTruthy();
    expect(screen.getByLabelText<HTMLSelectElement>('枠 reviewer（エージェント）').value).toBe('@taro/strict-reviewer');
    expect(screen.getByLabelText<HTMLSelectElement>('枠 notes（規則）').value).toBe('-');
    fireEvent.click(screen.getByRole('button', { name: '確かめる' }));
    await screen.findByRole('heading', { name: '組み立ての結果' });
    // The version opened is applicable as it is (no save needed).
    expect(screen.getByLabelText('プロジェクトのパス')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: '「My reviewer」の版 4 として保存' }));
    expect(await screen.findByText('先に別の保存がありました。開き直してください。')).toBeTruthy();
    expect(screen.getByText('req-cas-1')).toBeTruthy();
    expect(screen.queryByText('FG-AGENT-0023')).toBeNull();
    expect(server.to('POST', '/api/v1/user/agent-models/1/versions')[0]?.body).toEqual({
      expected_version: 3,
      source: SOURCE,
    });
  });

  it('the wait for a check is announced in a region that is always there', async () => {
    let release: (r: Response) => void = () => undefined;
    await openBuilder({
      'POST /api/v1/agent-builder/preview': () =>
        new Promise<Response>((resolve) => {
          release = resolve;
        }),
    });
    await compose();
    const region = screen
      .getAllByRole('status')
      .find((el) => el.closest('section')?.getAttribute('aria-labelledby') === 'builder-check');
    expect(region?.textContent).toBe('');
    fireEvent.click(screen.getByRole('button', { name: '確かめる' }));
    await waitFor(() => {
      expect(region?.textContent).toBe('組み立てています…');
    });
    release(json(200, PREVIEW));
    await screen.findByRole('heading', { name: '組み立ての結果' });
    expect(region?.textContent).toBe('');
  });

  it('a refused build, no bases and a missing version are said in words', async () => {
    await openBuilder({
      'POST /api/v1/agent-builder/preview': () =>
        apiError(422, 'この組み合わせは組み立てられません。', 'req-build-1', 'FG-AGENT-0008'),
    });
    await compose();
    fireEvent.click(screen.getByRole('button', { name: '確かめる' }));
    expect(await screen.findByText('この組み合わせは組み立てられません。')).toBeTruthy();
    expect(screen.getByText('req-build-1')).toBeTruthy();
    expect(screen.queryByRole('heading', { name: '組み立ての結果' })).toBeNull();
  });

  it('no base yet: an empty state with the way to the bases', async () => {
    await openBuilder({ 'GET /api/v1/agent-parts': () => json(200, { parts: CATALOG }) });
    expect(await screen.findByText('使えるベースがまだありません。')).toBeTruthy();
    expect(screen.getByRole('link', { name: 'マーケットプレイスでベースを見る' }).getAttribute('href')).toBe(
      '/-/marketplace?kind=base',
    );
  });

  it('a version that is not the caller’s (404 from the list) is an empty state, not a crash', async () => {
    await openBuilder(
      {
        'GET /api/v1/user/agent-models': () => json(200, { models: [] }),
        'GET /api/v1/user/agent-models/5/versions': () => apiError(404, '見つかりません。', 'req-404-m'),
      },
      '/-/marketplace/-/builder?model=5&version=1',
    );
    expect(await screen.findByText('見つかりません。')).toBeTruthy();
    expect(screen.getByText('req-404-m')).toBeTruthy();
  });

  it('the catalog error is shown with its request id', async () => {
    await openBuilder({ 'GET /api/v1/agent-parts': () => apiError(503, '混み合っています。', 'req-busy-1') });
    expect(await screen.findByText('混み合っています。')).toBeTruthy();
    expect(screen.getByText('req-busy-1')).toBeTruthy();
  });
});

describe('My models', () => {
  async function openModels(over: Record<string, Handler> = {}) {
    const server = mockServer(routes(over));
    const view = await renderApp({ fetch: server.fetch, path: '/-/marketplace/-/models', lang: 'ja' });
    await screen.findByRole('heading', { level: 1, name: 'マイモデル' });
    return { server, ...view };
  }

  it('lists the models in use and the archived ones apart, with versions on demand', async () => {
    const { server } = await openModels({
      'GET /api/v1/user/agent-models': () => json(200, { models: [MODEL, OLD_MODEL] }),
      'GET /api/v1/user/agent-models/1/versions': () => json(200, { versions: VERSIONS }),
      'GET /api/v1/user/agent-models/1/versions/2/export.zip': () =>
        new Response(new Uint8Array([80, 75]), { status: 200, headers: { 'content-type': 'application/zip' } }),
    });
    const active = await screen.findByRole('heading', { name: '使えるモデル（1）' });
    const archived = screen.getByRole('heading', { name: 'アーカイブ済み（1）' });
    const activeSection = active.closest('section');
    const archivedSection = archived.closest('section');
    if (activeSection === null || archivedSection === null) throw new Error('sections');
    expect(within(activeSection).getByRole('heading', { name: 'My reviewer' })).toBeTruthy();
    expect(within(archivedSection).getByRole('heading', { name: 'Old model' })).toBeTruthy();
    // An archived model is read-only: no apply, no archive.
    expect(within(archivedSection).queryByRole('button', { name: /アーカイブ/ })).toBeNull();
    expect(within(archivedSection).queryByRole('button', { name: /プロジェクトに適用/ })).toBeNull();
    expect(
      within(activeSection).getByRole('link', { name: 'ビルダーで開く: My reviewer' }).getAttribute('href'),
    ).toBe('/-/marketplace/-/builder?model=1&version=3');

    const toggle = within(activeSection).getByRole('button', { name: '版を見る' });
    expect(toggle.getAttribute('aria-expanded')).toBe('false');
    fireEvent.click(toggle);
    expect(toggle.getAttribute('aria-expanded')).toBe('true');
    const table = await screen.findByRole('table', { name: '「My reviewer」の版' });
    expect(within(table).getAllByRole('row')).toHaveLength(4);
    const row = within(table).getByRole('rowheader', { name: '版 2' }).closest('tr');
    if (row === null) throw new Error('row');
    fireEvent.click(within(row).getByRole('button', { name: 'ZIP: 版 2' }));
    expect(within(activeSection).getByRole('button', { name: 'ZIP: My reviewer' })).toBeTruthy();
    await waitFor(() => {
      expect(server.to('GET', '/api/v1/user/agent-models/1/versions/2/export.zip')).toHaveLength(1);
    });
    await waitFor(() => {
      expect(downloads).toHaveLength(1);
    });
    expect(await violations(document.body)).toEqual([]);
  });

  it('archives only after the confirm dialog, and says so', async () => {
    let archived = false;
    const { server } = await openModels({
      'GET /api/v1/user/agent-models': () =>
        json(200, { models: [archived ? { ...MODEL, archived_at: '2026-12-08T00:00:00Z' } : MODEL] }),
      'POST /api/v1/user/agent-models/1/archive': () => {
        archived = true;
        return json(200, { model_id: 1, archived_now: true });
      },
    });
    fireEvent.click(await screen.findByRole('button', { name: '「My reviewer」をアーカイブ' }));
    const dialog = await screen.findByRole('dialog', { name: '「My reviewer」をアーカイブしますか？' });
    expect(server.to('POST', '/api/v1/user/agent-models/1/archive')).toHaveLength(0);
    expect(await violations(document.body)).toEqual([]);
    fireEvent.click(within(dialog).getByRole('button', { name: 'アーカイブする' }));
    expect(await screen.findByText('「My reviewer」をアーカイブしました。')).toBeTruthy();
    expect(server.to('POST', '/api/v1/user/agent-models/1/archive')).toHaveLength(1);
    expect(await screen.findByText(/使えるモデルはありません。/)).toBeTruthy();
  });

  it('a refused archive keeps the dialog open with the server message', async () => {
    await openModels({
      'GET /api/v1/user/agent-models': () => json(200, { models: [MODEL] }),
      'POST /api/v1/user/agent-models/1/archive': () => apiError(403, 'ブラウザからだけできます。', 'req-arch-1'),
    });
    fireEvent.click(await screen.findByRole('button', { name: '「My reviewer」をアーカイブ' }));
    const dialog = await screen.findByRole('dialog');
    fireEvent.click(within(dialog).getByRole('button', { name: 'アーカイブする' }));
    expect(await within(dialog).findByText('ブラウザからだけできます。')).toBeTruthy();
    expect(within(dialog).getByText('req-arch-1')).toBeTruthy();
  });

  it('applies a model from its card in a dialog', async () => {
    const { server } = await openModels({
      'GET /api/v1/user/agent-models': () => json(200, { models: [MODEL] }),
      'GET /api/v1/namespaces/resolve': (c) =>
        c.query.get('path') === 'acme'
          ? json(200, { canonical_path: 'acme', kind: 'group', moved: false, namespace_id: 30, group_id: 3 })
          : json(200, RESOLVE_PROJECT),
      'POST /api/v1/user/agent-models/1/versions/3/apply': () =>
        json(201, {
          branch: 'agent-builder/abab',
          commit_sha: 'c'.repeat(40),
          merge_request: null,
          merge_request_error: { error_code: 'FG-X-0001', message: 'MR を開けませんでした。' },
          preview: {},
        }),
    });
    fireEvent.click(await screen.findByRole('button', { name: 'プロジェクトに適用: My reviewer' }));
    const dialog = await screen.findByRole('dialog', { name: '「My reviewer」の版 3 をプロジェクトに適用' });
    fireEvent.change(within(dialog).getByLabelText('プロジェクトのパス'), { target: { value: 'acme' } });
    fireEvent.click(within(dialog).getByRole('button', { name: 'MR を作る' }));
    expect((await within(dialog).findAllByText('プロジェクトのパスは グループ/プロジェクト の形で入れてください。')).length).toBeGreaterThan(0);
    fireEvent.change(within(dialog).getByLabelText('プロジェクトのパス'), { target: { value: 'acme/forge-web' } });
    fireEvent.click(within(dialog).getByRole('button', { name: 'MR を作る' }));
    expect(await within(dialog).findByText(/ブランチ agent-builder\/abab にコミットしましたが、MR は作れませんでした。/)).toBeTruthy();
    expect(server.to('POST', '/api/v1/user/agent-models/1/versions/3/apply')[0]?.body).toEqual({ project_id: 7 });
  });

  it('empty and error states', async () => {
    await openModels();
    expect(await screen.findByText('まだマイモデルがありません。')).toBeTruthy();
    expect(screen.getAllByRole('link', { name: 'エージェントを組み立てる' }).length).toBeGreaterThan(0);
    expect(await violations(document.body)).toEqual([]);
  });

  it('a failed list shows the server message and request id', async () => {
    await openModels({ 'GET /api/v1/user/agent-models': () => apiError(500, '読めませんでした。', 'req-list-1') });
    expect(await screen.findByText('読めませんでした。')).toBeTruthy();
    expect(screen.getByText('req-list-1')).toBeTruthy();
  });
});

describe('the project’s agent settings: apply from My models', () => {
  const API = '/api/v1/projects/7';
  const B = `${API}/agent-builder`;
  function projectRoutes(over: Record<string, Handler> = {}): Record<string, Handler> {
    return {
      ...signedIn(),
      'GET /api/v1/namespaces/resolve': () => json(200, RESOLVE_PROJECT),
      [`GET ${API}`]: () => json(200, { ...PROJECT, role: 'developer' }),
      [`GET ${API}/repository/refs`]: () => json(200, REFS_FILLED),
      [`GET ${B}`]: () => json(200, { builds: [] }),
      [`GET ${B}/updates`]: () =>
        json(200, { available: false, reason: 'up_to_date', parts: [], preview: null, can_update: true }),
      [`POST ${B}/recommend`]: () =>
        json(200, { source: 'rules', degraded: false, llm: { state: 'ready', dropped: 0 }, suggested: [], unavailable: [], parts: [] }),
      'GET /api/v1/agent-parts': () => json(200, { parts: PARTS }),
      ...over,
    };
  }

  it('applies the chosen version of a model to this project', async () => {
    const server = mockServer(
      projectRoutes({
        'GET /api/v1/user/agent-models': () => json(200, { models: [MODEL, OLD_MODEL] }),
        'GET /api/v1/user/agent-models/1/versions': () => json(200, { versions: VERSIONS }),
        'POST /api/v1/user/agent-models/1/versions/2/apply': () =>
          json(201, { branch: 'agent-builder/abab', commit_sha: 'c'.repeat(40), merge_request: { iid: 31 }, merge_request_error: null, preview: {} }),
      }),
    );
    await renderApp({ fetch: server.fetch, path: '/acme/forge-web/-/settings/agent', lang: 'ja' });
    await screen.findByRole('heading', { name: 'マイモデルから適用' });
    const model = await screen.findByLabelText<HTMLSelectElement>('マイモデル');
    // Archived models are not offered.
    expect(within(model).queryByRole('option', { name: 'Old model' })).toBeNull();
    const version = screen.getByLabelText<HTMLSelectElement>('版');
    await waitFor(() => {
      expect(within(version).getAllByRole('option')).toHaveLength(3);
    });
    fireEvent.change(version, { target: { value: '2' } });
    expect(screen.getByRole('link', { name: 'マーケットプレイスのビルダーで組み立てる' }).getAttribute('href')).toBe(
      '/-/marketplace/-/builder?model=1&version=2',
    );
    fireEvent.click(screen.getByRole('button', { name: 'この版で MR を作る' }));
    expect(await screen.findByText('acme/forge-web に MR !31 を作りました。人の承認を待ちます。')).toBeTruthy();
    expect(server.to('POST', '/api/v1/user/agent-models/1/versions/2/apply')[0]?.body).toEqual({ project_id: 7 });
    expect(await violations(document.body)).toEqual([]);
  });

  it('nothing is applied before the versions are read; a failed read offers a retry', async () => {
    let fail = true;
    const server = mockServer(
      projectRoutes({
        'GET /api/v1/user/agent-models': () => json(200, { models: [MODEL] }),
        'GET /api/v1/user/agent-models/1/versions': () =>
          fail ? apiError(500, '版を読めませんでした。', 'req-ver-1') : json(200, { versions: VERSIONS }),
      }),
    );
    await renderApp({ fetch: server.fetch, path: '/acme/forge-web/-/settings/agent', lang: 'ja' });
    expect(await screen.findByText('版を読めませんでした。')).toBeTruthy();
    expect(screen.getByText('req-ver-1')).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'この版で MR を作る' })).toBeNull();
    fail = false;
    fireEvent.click(screen.getByRole('button', { name: 'もう一度試す' }));
    expect(await screen.findByRole('button', { name: 'この版で MR を作る' })).toBeTruthy();
  });

  it('no model yet: a line with the way to the builder; the generate flow stays', async () => {
    const server = mockServer(projectRoutes());
    await renderApp({ fetch: server.fetch, path: '/acme/forge-web/-/settings/agent', lang: 'ja' });
    expect(await screen.findByText(/マイモデルはまだありません。/)).toBeTruthy();
    expect(screen.getByRole('link', { name: 'マーケットプレイスのビルダーで組み立てる' }).getAttribute('href')).toBe(
      '/-/marketplace/-/builder',
    );
    expect(await screen.findByRole('heading', { name: '部品を選ぶ' })).toBeTruthy();
  });
});

describe('公式 / 未審査', () => {
  it('the catalog cards and the part page say the tier in words; a base links to the builder', async () => {
    const server = mockServer(
      routes({
        'GET /api/v1/agent-parts/std-base': () => json(200, { slug: 'std-base', versions: [BASE_DETAIL.version] }),
      }),
    );
    const view = await renderApp({ fetch: server.fetch, path: '/-/marketplace', lang: 'ja' });
    const list = await screen.findByRole('list', { name: '部品' });
    const card = (slug: string) => {
      const li = within(list).getByRole('link', { name: slug }).closest('li');
      if (li === null) throw new Error(slug);
      return li;
    };
    expect(within(card('@taro/strict-reviewer')).getByText('未審査')).toBeTruthy();
    expect(within(card('review-skill')).getByText('公式')).toBeTruthy();
    expect(screen.getByRole('link', { name: 'エージェントを組み立てる' }).getAttribute('href')).toBe('/-/marketplace/-/builder');
    expect(screen.getByRole('link', { name: 'マイモデル' }).getAttribute('href')).toBe('/-/marketplace/-/models');
    view.unmount();

    await renderApp({ fetch: server.fetch, path: '/-/marketplace/std-base', lang: 'ja' });
    await screen.findByRole('heading', { level: 1, name: 'std-base' });
    expect(screen.getByText('公式')).toBeTruthy();
    expect(screen.getByRole('link', { name: 'このベースでエージェントを組み立てる' }).getAttribute('href')).toBe(
      '/-/marketplace/-/builder?base=std-base%401.0.0',
    );
  });
});
