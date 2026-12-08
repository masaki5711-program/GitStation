// Plan 16 §11.5 P4: the administrator's switch that forbids community
// (unreviewed) parts, and the "contains unreviewed parts" band.
// - The switch asks first and says the impact (published versions, what is
//   refused, locks go red); cancel sends nothing; confirm sends the CSRF
//   header and shows the new state. A refusal shows its message in place.
// - The band names the community parts of a merge request's lock and says it
//   is not merged automatically; nothing without one; the forbidden line only
//   while forbidden. The project's agent settings show it for the default
//   branch's lock. axe on both.
import axe from 'axe-core';
import { fireEvent, screen, waitFor, within } from '@testing-library/react';
import { describe, expect, it } from 'vitest';

import { apiError, mockServer, PROJECT, RESOLVE_PROJECT, SESSION, signedIn, signedInAdmin, type Handler } from './mock';
import { agentLock, MR_API, MR_SCREENS, mrRoutes } from './mr-fixtures';
import { json, renderApp } from './render';

const GET = '/api/v1/agent-community-policy';
const PUT = '/api/v1/admin/agent-community-policy';
const ADMIN_PATH = '/taro/-/settings?tab=admin';

const policy = (over: Record<string, unknown> = {}) => ({
  forbidden: false,
  changed: null,
  published_community_versions: 4,
  updated: false,
  ...over,
});

const admin = (over: Record<string, Handler> = {}) => ({
  ...signedInAdmin(),
  'GET /api/v1/namespaces/resolve': () =>
    json(200, { canonical_path: 'taro', kind: 'user', moved: false, namespace_id: 55, user_id: 5 }),
  'GET /api/v1/admin/users': () => json(200, { items: [], next_cursor: null, has_more: false }),
  [`GET ${GET}`]: () => json(200, policy()),
  ...over,
});

const section = async (name: string) =>
  (await screen.findByRole('heading', { level: 2, name })).closest('section') as HTMLElement;

async function violations(root: HTMLElement): Promise<string[]> {
  const result = await axe.run(root, {
    rules: { 'color-contrast': { enabled: false }, region: { enabled: false } },
  });
  return result.violations.map((v) => v.id);
}

describe('the community-part switch (administration)', () => {
  it('asks with the impact, cancel sends nothing, confirm forbids with the CSRF header', async () => {
    const server = mockServer(
      admin({
        [`PUT ${PUT}`]: (c) =>
          json(
            200,
            policy({
              forbidden: (c.body as { forbidden: boolean }).forbidden,
              changed: { by: 5, at: '2026-12-08T01:02:03Z' },
              updated: true,
            }),
          ),
      }),
    );
    await renderApp({ fetch: server.fetch, path: ADMIN_PATH, lang: 'en' });
    const s = await section('Community (unreviewed) parts');
    expect(await within(s).findByText('Now: allowed')).toBeTruthy();
    expect(within(s).getByText('Unreviewed part versions published: 4')).toBeTruthy();

    fireEvent.click(within(s).getByRole('button', { name: 'Forbid' }));
    const dialog = screen.getByRole('dialog');
    expect(within(dialog).getByText(/4 unreviewed part version\(s\) are published/)).toBeTruthy();
    expect(within(dialog).getByText(/fails forge\/agent-lock/)).toBeTruthy();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));
    expect(server.to('PUT', PUT)).toHaveLength(0);

    fireEvent.click(within(s).getByRole('button', { name: 'Forbid' }));
    fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Forbid' }));
    await waitFor(() => {
      expect(server.to('PUT', PUT)).toHaveLength(1);
    });
    const put = server.to('PUT', PUT)[0];
    expect(put?.body).toEqual({ forbidden: true });
    expect(put?.headers.get('X-GitStation-CSRF')).toBe(SESSION.csrf_token);
    expect(await within(s).findByText('Community parts are now forbidden.')).toBeTruthy();
    expect(within(s).getByText('Now: forbidden')).toBeTruthy();
    expect(within(s).getByRole('button', { name: 'Allow' })).toBeTruthy();
    expect(await violations(s)).toEqual([]);
  });

  it('allowing again says what that means; a refusal shows its message and request id', async () => {
    const server = mockServer(
      admin({
        [`GET ${GET}`]: () => json(200, policy({ forbidden: true, changed: { by: 5, at: '2026-12-08T01:02:03Z' } })),
        [`PUT ${PUT}`]: () => apiError(403, 'Only an administrator signed in on the web can do this.', 'req-pol-1', 'FG-AUTH-0002'),
      }),
    );
    await renderApp({ fetch: server.fetch, path: ADMIN_PATH, lang: 'en' });
    const s = await section('Community (unreviewed) parts');
    expect(await within(s).findByText('Now: forbidden')).toBeTruthy();
    fireEvent.click(within(s).getByRole('button', { name: 'Allow' }));
    const dialog = screen.getByRole('dialog');
    expect(within(dialog).getByText(/never merged automatically/)).toBeTruthy();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Allow' }));
    expect(await within(dialog).findByText(/Only an administrator signed in on the web/)).toBeTruthy();
    expect(within(dialog).getByText('req-pol-1')).toBeTruthy();
    expect(server.to('PUT', PUT)[0]?.body).toEqual({ forbidden: false });
  });

  it('a person who is not an administrator never reads or sees the switch', async () => {
    const server = mockServer({
      ...signedIn(),
      'GET /api/v1/namespaces/resolve': () =>
        json(200, { canonical_path: 'taro', kind: 'user', moved: false, namespace_id: 55, user_id: 5 }),
      'GET /api/v1/user/tokens': () => json(200, { items: [] }),
    });
    await renderApp({ fetch: server.fetch, path: ADMIN_PATH, lang: 'en' });
    await screen.findByRole('heading', { name: 'Access tokens' });
    expect(screen.queryByText('Community (unreviewed) parts')).toBeNull();
    expect(server.to('PUT', PUT)).toHaveLength(0);
  });
});

describe('the unreviewed-parts band', () => {
  const VIEW = `${MR_SCREENS}/pull/3`;
  const openMr = async (lock: Record<string, unknown>, lang: 'en' | 'ja' = 'ja') => {
    const server = mockServer(mrRoutes({ [`GET ${MR_API}/3/agent-lock`]: () => json(200, agentLock(lock)) }));
    await renderApp({ fetch: server.fetch, path: VIEW, lang });
    await screen.findByRole('heading', { level: 1, name: /Synthetic change 3/ });
    return server;
  };

  it('names the community parts of the merge request and says it is not merged automatically', async () => {
    await openMr({ has_lock: true, parts: 3, community_parts: ['@ada/notes@1.2.0'], unreviewed: true });
    const band = await screen.findByTestId('unreviewed-band');
    expect(within(band).getByRole('heading', { name: '未審査の部品を含む — 自動マージされません' })).toBeTruthy();
    expect(within(band).getByText('@ada/notes@1.2.0')).toBeTruthy();
    expect(within(band).queryByText(/管理者がコミュニティの部品を禁止/)).toBeNull();
    expect(await violations(band)).toEqual([]);
  });

  it('says forge/agent-lock fails while the instance forbids community parts', async () => {
    await openMr(
      { has_lock: true, parts: 1, community_parts: ['@ada/notes@1.2.0'], unreviewed: true, community_forbidden: true },
      'en',
    );
    const band = await screen.findByTestId('unreviewed-band');
    expect(within(band).getByText(/so forge\/agent-lock fails/)).toBeTruthy();
  });

  it('shows nothing for a lock without community parts', async () => {
    const server = await openMr({ has_lock: true, parts: 2 });
    await waitFor(() => {
      expect(server.to('GET', `${MR_API}/3/agent-lock`).length).toBeGreaterThan(0);
    });
    expect(screen.queryByTestId('unreviewed-band')).toBeNull();
  });

  it("the project's agent settings show it for the default branch's lock", async () => {
    const API = '/api/v1/projects/7';
    const server = mockServer({
      ...signedIn(),
      'GET /api/v1/namespaces/resolve': () => json(200, RESOLVE_PROJECT),
      [`GET ${API}`]: () => json(200, { ...PROJECT, role: 'developer' }),
      [`GET ${API}/agent-builder`]: () => json(200, { builds: [] }),
      [`GET ${API}/agent-builder/updates`]: () =>
        json(200, {
          available: false,
          reason: 'up_to_date',
          parts: [],
          preview: null,
          can_update: true,
          locked_community: ['@ada/notes@1.2.0'],
        }),
      [`GET ${GET}`]: () => json(200, policy({ forbidden: true })),
      'GET /api/v1/agent-parts': () => json(200, { parts: [] }),
    });
    await renderApp({ fetch: server.fetch, path: '/acme/forge-web/-/settings/agent', lang: 'ja' });
    const band = await screen.findByTestId('unreviewed-band');
    expect(within(band).getByText('@ada/notes@1.2.0')).toBeTruthy();
    expect(await within(band).findByText(/管理者がコミュニティの部品を禁止/)).toBeTruthy();
  });
});
