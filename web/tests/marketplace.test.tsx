// Plan 16 A8: /-/marketplace (tabs by kind, beta / stable, the capability
// marks), one part's page, and the publish dialog (the CI result and the
// capability diff). The named tests: the marks are read aloud as words
// (never a colour alone), and nobody is shown a button the server would
// refuse them — publish, promote and revoke follow the caller's role on the
// publishing group, promoting a part that uses the network an
// administrator's. axe checks the screens.
import axe from 'axe-core';
import { fireEvent, screen, waitFor, within } from '@testing-library/react';
import { describe, expect, it } from 'vitest';

import {
  capabilityDiff,
  groupPathOf,
  hasCommunityNamespace,
  orderedCapabilities,
  updateChanges,
} from '../src/api/marketplace';
import { CATALOG, marketRoutes, version } from './marketplace-fixtures';
import { apiError, mockServer, SESSION, signedInAdmin, type Handler } from './mock';
import { json, renderApp } from './render';

async function violations(root: HTMLElement): Promise<string[]> {
  const result = await axe.run(root, {
    runOnly: { type: 'tag', values: ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'] },
    rules: { 'color-contrast': { enabled: false }, region: { enabled: false } },
  });
  return result.violations.map((v) => `${v.id}: ${v.help} (${v.nodes.map((n) => n.target.join(' ')).join(', ')})`);
}

async function openCatalog(groupRole: string | null, over: Record<string, Handler> = {}, path = '/-/marketplace') {
  const server = mockServer(marketRoutes(groupRole, over));
  const view = await renderApp({ fetch: server.fetch, path, lang: 'ja' });
  await screen.findByRole('heading', { level: 1, name: 'マーケットプレイス' });
  return { server, ...view };
}

const PART_PATH = '/api/v1/agent-parts/fmt-hook';
const FMT_VERSIONS = {
  slug: 'fmt-hook',
  versions: [
    version({ slug: 'fmt-hook', kind: 'hook', version: '0.3.0', channel: 'beta', capabilities: ['exec', 'permissions'] }),
    version({ slug: 'fmt-hook', kind: 'hook', version: '0.2.0', channel: 'stable', capabilities: ['exec'] }),
    version({
      slug: 'fmt-hook',
      kind: 'hook',
      version: '0.1.0',
      state: 'revoked',
      revoked_at: '2026-11-10T00:00:00Z',
      revoked_by: 9,
      revoked_reason: 'bad hook',
    }),
  ],
};
const FMT_DETAIL = {
  version: FMT_VERSIONS.versions[0],
  files: [{ path: '.claude/hooks/fmt.js', mode: '100755', sha256: 'f'.repeat(64), size: 2048 }],
};

async function openPart(groupRole: string | null, over: Record<string, Handler> = {}) {
  const server = mockServer(
    marketRoutes(groupRole, {
      [`GET ${PART_PATH}`]: () => json(200, FMT_VERSIONS),
      [`GET ${PART_PATH}/versions/0.3.0`]: () => json(200, FMT_DETAIL),
      ...over,
    }),
  );
  const view = await renderApp({ fetch: server.fetch, path: '/-/marketplace/fmt-hook', lang: 'ja' });
  await screen.findByRole('heading', { level: 1, name: 'fmt-hook' });
  return { server, ...view };
}

describe('marketplace helpers', () => {
  it('orders capabilities, diffs them and orders an update', () => {
    expect(orderedCapabilities(['fs-write', 'zzz', 'exec'])).toEqual(['exec', 'fs-write', 'zzz']);
    expect(capabilityDiff(['exec'], ['exec', 'network'])).toEqual({ added: ['network'], removed: [], kept: ['exec'] });
    expect(capabilityDiff(['exec', 'permissions'], [])).toEqual({ added: [], removed: ['exec', 'permissions'], kept: [] });
    expect(groupPathOf('acme/sub/parts')).toBe('acme/sub');
    expect(groupPathOf('parts')).toBeNull();
    expect(hasCommunityNamespace('taro')).toBe(true);
    expect(hasCommunityNamespace('admin')).toBe(false);
    expect(hasCommunityNamespace('ta.ro')).toBe(false);
    const part = (slug: string, locked: string | null, revoked: boolean, next: string | null) => ({
      slug,
      kind: 'skill',
      locked_version: locked,
      locked_revoked: revoked,
      next_version: next,
    });
    // Revoked first, unchanged parts left out, the server's order kept.
    expect(
      updateChanges([part('a', '1.0.0', false, '1.1.0'), part('b', '1.0.0', false, '1.0.0'), part('c', '2.0.0', true, null)]).map(
        (p) => p.slug,
      ),
    ).toEqual(['c', 'a']);
    // A revoked version picked again (no replacement yet) is still listed.
    expect(updateChanges([part('d', '1.0.0', true, '1.0.0')]).map((p) => p.slug)).toEqual(['d']);
  });
});

describe('marketplace: the catalog', () => {
  it('capability marks are read aloud as words, never a colour alone', async () => {
    await openCatalog('developer');
    const card = (await screen.findByRole('link', { name: 'fmt-hook' })).closest('li');
    expect(card).not.toBeNull();
    const marks = within(card as HTMLElement).getByRole('list', { name: '能力' });
    const items = within(marks).getAllByRole('listitem').map((li) => li.textContent);
    expect(items).toEqual(['コマンドを実行する', '権限の設定を広げる']);
    // The channel is a word too.
    expect(within(card as HTMLElement).getByText('beta')).toBeTruthy();
    const mcp = (await screen.findByRole('link', { name: 'kanflow-mcp' })).closest('li') as HTMLElement;
    expect(within(mcp).getByRole('list', { name: '能力' }).textContent).toContain('ネットワークを使う');
    const plain = (await screen.findByRole('link', { name: 'review-skill' })).closest('li') as HTMLElement;
    expect(within(plain).getByText('特別な能力はありません')).toBeTruthy();
    expect(await violations(document.body)).toEqual([]);
  });

  it('tabs by kind and the channel filter ask the server', async () => {
    const { server } = await openCatalog('developer');
    const tabs = screen.getByRole('navigation', { name: '部品の種類' });
    fireEvent.click(within(tabs).getByRole('link', { name: 'フック' }));
    await waitFor(() => {
      expect(server.to('GET', '/api/v1/agent-parts').some((c) => c.query.get('kind') === 'hook')).toBe(true);
    });
    expect(within(tabs).getByRole('link', { name: 'フック' }).getAttribute('aria-current')).toBe('page');
    fireEvent.change(screen.getByLabelText('チャンネル'), { target: { value: 'stable' } });
    await waitFor(() => {
      expect(
        server.to('GET', '/api/v1/agent-parts').some((c) => c.query.get('kind') === 'hook' && c.query.get('channel') === 'stable'),
      ).toBe(true);
    });
  });

  it('a Developer of the publishing group sees no publish button', async () => {
    const { server } = await openCatalog('developer');
    await waitFor(() => {
      expect(server.to('GET', '/api/v1/groups/3')).toHaveLength(1);
    });
    await screen.findByRole('link', { name: 'review-skill' });
    expect(screen.queryByRole('button', { name: '部品を公開' })).toBeNull();
  });

  it('a Maintainer of the publishing group publishes: the CI result and the capability diff', async () => {
    const published = version({
      slug: 'fmt-hook',
      kind: 'hook',
      version: '0.4.0',
      channel: 'beta',
      ci_pipeline_id: 912,
      capabilities: ['exec', 'network'],
    });
    const { server } = await openCatalog('maintainer', {
      [`POST ${PART_PATH}/versions`]: () => json(201, { version: published, files: [] }),
    });
    fireEvent.click(await screen.findByRole('button', { name: '部品を公開' }));
    const dialog = await screen.findByRole('dialog', { name: '部品を公開' });
    fireEvent.change(within(dialog).getByLabelText('部品'), { target: { value: 'fmt-hook' } });
    fireEvent.change(within(dialog).getByLabelText('版'), { target: { value: '0.4.0' } });
    // Before publishing: what the newest version declares now.
    expect(within(dialog).getByText('いまの最新版 0.3.0 の能力')).toBeTruthy();
    fireEvent.click(within(dialog).getByRole('button', { name: '公開する' }));
    await waitFor(() => {
      expect(server.to('POST', `${PART_PATH}/versions`)).toHaveLength(1);
    });
    const post = server.to('POST', `${PART_PATH}/versions`)[0];
    expect(post?.body).toEqual({ tag: 'fmt-hook/v0.4.0' });
    expect(post?.headers.get('X-GitStation-CSRF')).toBe(SESSION.csrf_token);
    const result = await within(dialog).findByRole('status');
    expect(result.textContent).toContain('0.4.0 を beta として公開しました');
    expect(within(dialog).getByRole('link', { name: 'CI パイプライン #912 は成功しています' }).getAttribute('href')).toBe(
      '/acme/agent-parts/-/pipelines/912',
    );
    const added = within(dialog).getByRole('list', { name: '増えた能力' });
    expect(added.textContent).toContain('ネットワークを使う');
    const removed = within(dialog).getByRole('list', { name: 'なくなった能力' });
    expect(removed.textContent).toContain('権限の設定を広げる');
    expect(await violations(dialog)).toEqual([]);
  });

  it('a refused publish shows the server message and the request id', async () => {
    await openCatalog('maintainer', {
      [`POST ${PART_PATH}/versions`]: () =>
        apiError(409, 'このコミットの最新のパイプラインが成功していません。', 'req-ci-red', 'FG-AGENT-0004'),
    });
    fireEvent.click(await screen.findByRole('button', { name: '部品を公開' }));
    const dialog = await screen.findByRole('dialog', { name: '部品を公開' });
    fireEvent.change(within(dialog).getByLabelText('部品'), { target: { value: 'fmt-hook' } });
    fireEvent.change(within(dialog).getByLabelText('版'), { target: { value: '0.4.0' } });
    fireEvent.click(within(dialog).getByRole('button', { name: '公開する' }));
    expect(await within(dialog).findByText('このコミットの最新のパイプラインが成功していません。')).toBeTruthy();
    expect(within(dialog).getByText('req-ci-red')).toBeTruthy();
  });

  it('the publish form says what is missing before asking', async () => {
    const { server } = await openCatalog('maintainer');
    fireEvent.click(await screen.findByRole('button', { name: '部品を公開' }));
    const dialog = await screen.findByRole('dialog', { name: '部品を公開' });
    fireEvent.click(within(dialog).getByRole('button', { name: '公開する' }));
    expect(await within(dialog).findAllByText('部品の名前（slug）を入れてください。')).not.toHaveLength(0);
    expect(server.to('POST', `${PART_PATH}/versions`)).toHaveLength(0);
  });

  it('empty and error states', async () => {
    await openCatalog('developer', { 'GET /api/v1/agent-parts': () => json(200, { parts: [] }) });
    expect(await screen.findByText('この条件の部品はまだありません。')).toBeTruthy();
    document.body.innerHTML = '';
    await openCatalog('developer', {
      'GET /api/v1/agent-parts': () => apiError(500, '一覧を読めませんでした。', 'req-list-1'),
    });
    expect(await screen.findByText('一覧を読めませんでした。')).toBeTruthy();
    expect(screen.getByText('req-list-1')).toBeTruthy();
  });
});

describe('marketplace: one part', () => {
  it('shows the versions with their marks and files; no buttons for a Developer', async () => {
    await openPart('developer');
    const versions = screen.getByRole('table', { name: '版' });
    const rows = within(versions).getAllByRole('row');
    expect(rows).toHaveLength(4);
    expect(within(rows[1] as HTMLElement).getByRole('list', { name: '能力' }).textContent).toContain('コマンドを実行する');
    expect(within(rows[3] as HTMLElement).getByText('取り消し済み')).toBeTruthy();
    expect(within(rows[3] as HTMLElement).getByText('bad hook')).toBeTruthy();
    expect(await screen.findByText('.claude/hooks/fmt.js')).toBeTruthy();
    expect(screen.queryByRole('button', { name: /stable にする/ })).toBeNull();
    expect(screen.queryByRole('button', { name: /取り消す/ })).toBeNull();
    expect(await violations(document.body)).toEqual([]);
  });

  it('a Maintainer promotes the beta version and may revoke the live ones', async () => {
    const { server } = await openPart('maintainer', {
      [`POST ${PART_PATH}/versions/0.3.0/promote`]: () =>
        json(200, { changed: true, version: { ...FMT_DETAIL, version: { ...FMT_DETAIL.version, channel: 'stable' } } }),
    });
    await waitFor(() => {
      expect(screen.getByRole('button', { name: '0.3.0 を stable にする' })).toBeTruthy();
    });
    // The stable one cannot be promoted; the revoked one cannot be revoked.
    expect(screen.queryByRole('button', { name: '0.2.0 を stable にする' })).toBeNull();
    expect(screen.getByRole('button', { name: '0.2.0 を取り消す' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: '0.1.0 を取り消す' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: '0.3.0 を stable にする' }));
    await waitFor(() => {
      expect(server.to('POST', `${PART_PATH}/versions/0.3.0/promote`)).toHaveLength(1);
    });
    expect(await screen.findByText('0.3.0 を stable にしました。')).toBeTruthy();
  });

  it('promoting a part that uses the network is an administrator’s', async () => {
    const net = {
      slug: 'fmt-hook',
      versions: [version({ slug: 'fmt-hook', version: '0.3.0', channel: 'beta', capabilities: ['network'] })],
    };
    await openPart('maintainer', { [`GET ${PART_PATH}`]: () => json(200, net) });
    await screen.findByRole('button', { name: '0.3.0 を取り消す' });
    expect(screen.queryByRole('button', { name: '0.3.0 を stable にする' })).toBeNull();
    expect(screen.getByText('ネットワークを使う部品を stable にできるのは管理者だけです。')).toBeTruthy();
    document.body.innerHTML = '';
    const server = mockServer(
      marketRoutes(null, {
        ...signedInAdmin(),
        [`GET ${PART_PATH}`]: () => json(200, net),
        [`GET ${PART_PATH}/versions/0.3.0`]: () => json(200, FMT_DETAIL),
      }),
    );
    await renderApp({ fetch: server.fetch, path: '/-/marketplace/fmt-hook', lang: 'ja' });
    expect(await screen.findByRole('button', { name: '0.3.0 を stable にする' })).toBeTruthy();
  });

  it('revoking asks for a reason, then posts it', async () => {
    const { server } = await openPart('maintainer', {
      [`POST ${PART_PATH}/versions/0.2.0/revoke`]: () => json(200, FMT_DETAIL),
    });
    fireEvent.click(await screen.findByRole('button', { name: '0.2.0 を取り消す' }));
    const dialog = await screen.findByRole('dialog', { name: '0.2.0 を取り消す' });
    fireEvent.change(within(dialog).getByLabelText('理由'), { target: { value: 'leaks a token' } });
    fireEvent.click(within(dialog).getByRole('button', { name: '取り消す' }));
    await waitFor(() => {
      expect(server.to('POST', `${PART_PATH}/versions/0.2.0/revoke`)).toHaveLength(1);
    });
    expect(server.to('POST', `${PART_PATH}/versions/0.2.0/revoke`)[0]?.body).toEqual({ reason: 'leaks a token' });
  });

  it('a part that does not exist: the server message and request id', async () => {
    const server = mockServer(
      marketRoutes('developer', {
        [`GET ${PART_PATH}`]: () => apiError(404, '見つかりません。', 'req-404-part', 'FG-REPO-0005'),
      }),
    );
    await renderApp({ fetch: server.fetch, path: '/-/marketplace/fmt-hook', lang: 'ja' });
    expect(await screen.findByText('見つかりません。')).toBeTruthy();
    expect(screen.getByText('req-404-part')).toBeTruthy();
  });

  it('the catalog fixture has one of each mark', () => {
    expect(CATALOG.flatMap((p) => p.latest.capabilities).sort()).toEqual(['exec', 'network', 'permissions']);
  });
});

// Plan 16 §10.1 B4: the community tier — every signed-in person may open
// the form for their own namespace (@taro/…); the server decides again.
describe('marketplace: a community part', () => {
  const COMMUNITY = '/api/v1/community-parts/taro/notes';
  const mine = version({
    slug: '@taro/notes',
    version: '1.0.0',
    channel: 'beta',
    tier: 'community',
    owner_user_id: 5,
    owner_username: 'taro',
    ci_pipeline_id: null,
    tag: 'notes/v1.0.0',
  });

  it('a Developer publishes their own Markdown part from a project they maintain', async () => {
    const { server } = await openCatalog('developer', {
      [`POST ${COMMUNITY}/versions`]: () => json(201, { version: mine, files: [] }),
    });
    expect(screen.queryByRole('button', { name: '部品を公開' })).toBeNull();
    fireEvent.click(await screen.findByRole('button', { name: '自分の部品を公開' }));
    const dialog = await screen.findByRole('dialog', { name: '自分の部品を公開（コミュニティ）' });
    fireEvent.change(within(dialog).getByLabelText('プロジェクト'), { target: { value: 'taro/notes' } });
    fireEvent.change(within(dialog).getByLabelText('部品の名前'), { target: { value: 'notes' } });
    fireEvent.change(within(dialog).getByLabelText('版'), { target: { value: '1.0.0' } });
    expect(within(dialog).getByText('公開する部品: @taro/notes · タグ: notes/v1.0.0')).toBeTruthy();
    fireEvent.click(within(dialog).getByRole('button', { name: '公開する' }));
    await waitFor(() => {
      expect(server.to('POST', `${COMMUNITY}/versions`)).toHaveLength(1);
    });
    const post = server.to('POST', `${COMMUNITY}/versions`)[0];
    expect(post?.body).toEqual({ project: 'taro/notes', tag: 'notes/v1.0.0' });
    expect(post?.headers.get('X-GitStation-CSRF')).toBe(SESSION.csrf_token);
    const result = await within(dialog).findByRole('status');
    expect(result.textContent).toContain('@taro/notes 1.0.0 をコミュニティ（未レビュー）として公開しました。');
    expect(within(dialog).getByRole('link', { name: '部品のページを開く' }).getAttribute('href')).toBe(
      '/-/marketplace/%40taro%2Fnotes',
    );
    expect(await violations(dialog)).toEqual([]);
  });

  it('the address gstn prints opens the form with the name; a refusal shows the server message', async () => {
    await openCatalog(
      null,
      {
        [`POST ${COMMUNITY}/versions`]: () =>
          apiError(422, 'コミュニティの部品には Markdown だけを入れられます。', 'req-md-1', 'FG-AGENT-0018'),
      },
      '/-/marketplace?publish=community&name=notes',
    );
    const dialog = await screen.findByRole('dialog', { name: '自分の部品を公開（コミュニティ）' });
    expect(within(dialog).getByLabelText<HTMLInputElement>('部品の名前').value).toBe('notes');
    fireEvent.click(within(dialog).getByRole('button', { name: '公開する' }));
    expect(await within(dialog).findAllByText('プロジェクトのパスを入れてください。')).not.toHaveLength(0);
    fireEvent.change(within(dialog).getByLabelText('プロジェクト'), { target: { value: 'taro/notes' } });
    fireEvent.change(within(dialog).getByLabelText('版'), { target: { value: '1.0.0' } });
    fireEvent.click(within(dialog).getByRole('button', { name: '公開する' }));
    expect(await within(dialog).findByText('コミュニティの部品には Markdown だけを入れられます。')).toBeTruthy();
    expect(within(dialog).getByText('req-md-1')).toBeTruthy();
  });

  // ADR-0032 Amendment 2026-12-07: `gstn part publish --community notes
  // --project taro/notes --version 1.0.0` checks the tag, then names this
  // address; the form is filled, and only a person's click publishes.
  it('the address with a project and a version pre-fills the form; nothing is sent until the click', async () => {
    const { server } = await openCatalog(
      'developer',
      {
        [`POST ${COMMUNITY}/versions`]: () => json(201, { version: mine, files: [] }),
      },
      '/-/marketplace?publish=community&name=notes&project=taro/notes&version=1.0.0',
    );
    const dialog = await screen.findByRole('dialog', { name: '自分の部品を公開（コミュニティ）' });
    expect(within(dialog).getByLabelText<HTMLInputElement>('プロジェクト').value).toBe('taro/notes');
    expect(within(dialog).getByLabelText<HTMLInputElement>('部品の名前').value).toBe('notes');
    expect(within(dialog).getByLabelText<HTMLInputElement>('版').value).toBe('1.0.0');
    expect(within(dialog).getByText('公開する部品: @taro/notes · タグ: notes/v1.0.0')).toBeTruthy();
    expect(server.to('POST', `${COMMUNITY}/versions`)).toHaveLength(0);
    fireEvent.click(within(dialog).getByRole('button', { name: '公開する' }));
    await waitFor(() => {
      expect(server.to('POST', `${COMMUNITY}/versions`)).toHaveLength(1);
    });
    expect(server.to('POST', `${COMMUNITY}/versions`)[0]?.body).toEqual({ project: 'taro/notes', tag: 'notes/v1.0.0' });
  });

  // Review of 82a050e5 (LOW): gstn adds the commit it checked; the form shows
  // it and the files at that commit before the button, and sends it back so
  // the server refuses a tag moved since (FG-AGENT-0019).
  it('the address with a commit shows the commit and the files, and sends the commit back', async () => {
    const SHA = '0123456789abcdef0123456789abcdef01234567';
    const { server } = await openCatalog(
      'developer',
      {
        'GET /api/v1/namespaces/resolve': (c) =>
          c.query.get('path') === 'taro/notes'
            ? json(200, { namespace_id: 9, kind: 'project', canonical_path: 'taro/notes', moved: false, project_id: 42 })
            : json(404, { error_code: 'FG-REPO-0005', user_message: 'x', request_id: 'r' }),
        'GET /api/v1/projects/42/repository/tree': (c) => {
          const at = c.query.get('path');
          const entries =
            at === 'notes'
              ? [
                  { name: '.claude', path: 'notes/.claude', type: 'tree', mode: '040000', oid: 'a', size: null },
                  { name: 'part.toml', path: 'notes/part.toml', type: 'blob', mode: '100644', oid: 'b', size: 90 },
                ]
              : at === 'notes/.claude'
                ? [{ name: 'SKILL.md', path: 'notes/.claude/SKILL.md', type: 'blob', mode: '100644', oid: 'c', size: 40 }]
                : [];
          expect(c.query.get('ref')).toBe(SHA);
          return json(200, {
            ref: { type: 'commit', name: SHA, full_name: null, commit: SHA },
            path: at,
            oid: 't',
            entries,
            truncated: false,
          });
        },
        [`POST ${COMMUNITY}/versions`]: () =>
          apiError(409, 'タグが別のコミットに動きました。', 'req-moved-1', 'FG-AGENT-0019'),
      },
      `/-/marketplace?publish=community&name=notes&project=taro/notes&version=1.0.0&commit=${SHA}`,
    );
    const dialog = await screen.findByRole('dialog', { name: '自分の部品を公開（コミュニティ）' });
    expect(within(dialog).getByText('確かめたコミット: 0123456789ab')).toBeTruthy();
    const files = await within(dialog).findByRole('list', { name: '公開するファイル' });
    expect(within(files).getAllByRole('listitem').map((li) => li.textContent)).toEqual(['.claude/SKILL.md', 'part.toml']);
    fireEvent.click(within(dialog).getByRole('button', { name: '公開する' }));
    await waitFor(() => {
      expect(server.to('POST', `${COMMUNITY}/versions`)).toHaveLength(1);
    });
    expect(server.to('POST', `${COMMUNITY}/versions`)[0]?.body).toEqual({
      project: 'taro/notes',
      tag: 'notes/v1.0.0',
      expected_commit: SHA,
    });
    expect(await within(dialog).findByText('タグが別のコミットに動きました。')).toBeTruthy();
    // A changed field no longer matches what gstn checked: the commit is dropped.
    fireEvent.change(within(dialog).getByLabelText('版'), { target: { value: '1.0.1' } });
    expect(within(dialog).queryByText('確かめたコミット: 0123456789ab')).toBeNull();
    fireEvent.click(within(dialog).getByRole('button', { name: '公開する' }));
    await waitFor(() => {
      expect(server.to('POST', `${COMMUNITY}/versions`)).toHaveLength(2);
    });
    expect(server.to('POST', `${COMMUNITY}/versions`)[1]?.body).toEqual({ project: 'taro/notes', tag: 'notes/v1.0.1' });
  });

  it('a commit in the address that is not a commit id is ignored', async () => {
    const { server } = await openCatalog(
      null,
      {},
      '/-/marketplace?publish=community&name=notes&project=taro/notes&version=1.0.0&commit=main',
    );
    const dialog = await screen.findByRole('dialog', { name: '自分の部品を公開（コミュニティ）' });
    expect(within(dialog).queryByText(/確かめたコミット/)).toBeNull();
    expect(server.to('GET', '/api/v1/projects/42/repository/tree')).toHaveLength(0);
  });

  it('an over-long or odd project or version in the address is cut, not trusted', async () => {
    await openCatalog(null, {}, `/-/marketplace?publish=community&name=notes&project=${'a'.repeat(300)}&version=%201.0.0%20`);
    const dialog = await screen.findByRole('dialog', { name: '自分の部品を公開（コミュニティ）' });
    expect(within(dialog).getByLabelText<HTMLInputElement>('プロジェクト').value).toHaveLength(255);
    expect(within(dialog).getByLabelText<HTMLInputElement>('版').value).toBe('1.0.0');
    // The form's own checks still decide: one segment is not group/project.
    fireEvent.click(within(dialog).getByRole('button', { name: '公開する' }));
    expect(await within(dialog).findAllByText('プロジェクトのパスは グループ/プロジェクト の形で入れてください。')).not.toHaveLength(0);
  });

  it('its page reads the community API, says it is unreviewed and offers no official actions', async () => {
    const server = mockServer(
      marketRoutes('maintainer', {
        [`GET ${COMMUNITY}`]: () => json(200, { slug: '@taro/notes', versions: [mine] }),
        [`GET ${COMMUNITY}/versions/1.0.0`]: () => json(200, { version: mine, files: [] }),
      }),
    );
    await renderApp({ fetch: server.fetch, path: '/-/marketplace/%40taro%2Fnotes', lang: 'ja' });
    await screen.findByRole('heading', { level: 1, name: '@taro/notes' });
    expect(screen.getByText(/作った人がひとりで公開したもので、レビューされていません/)).toBeTruthy();
    expect(screen.getByText('持ち主: taro')).toBeTruthy();
    expect(screen.queryByRole('button', { name: /stable にする/ })).toBeNull();
    expect(screen.queryByRole('button', { name: /取り消す/ })).toBeNull();
    expect(server.to('GET', COMMUNITY)).toHaveLength(1);
  });
});
