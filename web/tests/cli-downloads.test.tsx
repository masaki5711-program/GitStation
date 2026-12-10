// The gstn downloads on the access-token page: for Windows first the
// beginner's path (download gstn.exe and double-click it, with the
// SmartScreen "More info" → "Run" note), then the one-line installer of
// each shipped target (with a copy button and the SmartScreen note),
// then only the shipped targets, each with its size and SHA-256 and a
// same-origin download link; a server that ships none says so; the setup
// steps are linked from the section and sign in with gstn setup (no token,
// ADR-0042 amendment 2026-12-07); /-/cli shows the same without a session.
import { fireEvent, screen, waitFor, within } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';

import { installCommand, installLabel } from '../src/pages/settings/cliInstall';

import { apiError, mockServer, signedIn } from './mock';
import { json, renderApp } from './render';

const SHA = 'ab'.repeat(32);
const PATH = '/taro/-/settings';

const user = (over: Record<string, unknown> = {}) => ({
  ...signedIn(),
  'GET /api/v1/namespaces/resolve': () =>
    json(200, { canonical_path: 'taro', kind: 'user', moved: false, namespace_id: 55, user_id: 5 }),
  'GET /api/v1/user/tokens': () => json(200, { items: [] }),
  ...over,
});

describe('gstn downloads', () => {
  it('lists the shipped targets with size, SHA-256 and a download link', async () => {
    const server = mockServer(
      user({
        'GET /api/v1/clients': () =>
          json(200, {
            items: [
              {
                name: 'gstn',
                target: 'linux-x86_64',
                version: '0.1.0+abc1234',
                sha256: SHA,
                size: 2048,
                download_path: '/api/v1/clients/gstn/linux-x86_64/binary',
              },
            ],
          }),
      }),
    );
    await renderApp({ fetch: server.fetch, path: PATH, lang: 'en' });
    const section = (await screen.findByRole('heading', { name: 'Download the CLI (gstn)' })).closest('section');
    expect(section).not.toBeNull();
    const scope = within(section as HTMLElement);
    expect(await scope.findByText(SHA)).toBeTruthy();
    expect(scope.getByText('0.1.0+abc1234')).toBeTruthy();
    const link = scope.getByRole('link', { name: 'Download for Linux (x86_64)' });
    expect(link.getAttribute('href')).toBe('/api/v1/clients/gstn/linux-x86_64/binary');
    expect(link.hasAttribute('download')).toBe(true);
    // Windows is not shipped: not offered, nor its double-click path.
    expect(scope.queryByRole('link', { name: /Windows/ })).toBeNull();
    expect(scope.queryByRole('heading', { name: 'Windows: download and double-click' })).toBeNull();
    expect(scope.queryByRole('note')).toBeNull();
    expect(scope.getByRole('link', { name: 'Setup steps' }).getAttribute('href')).toBe('#cli-setup');
    expect(scope.getByRole('heading', { name: 'Setup steps' }).id).toBe('cli-setup');
    // The sign-in is gstn setup (browser approval), never a token.
    expect(section?.textContent).toContain('gstn setup');
    expect(section?.textContent).not.toContain('auth login');
    expect(section?.textContent).not.toContain('Create a token');
    expect(scope.getByText(/Access tokens are only needed for scripts and CI/)).toBeTruthy();
    expect(server.unmatched).toEqual([]);
  });

  it('is shown at /-/cli without a session, and the sign-in screen links to it', async () => {
    const signedOut = () => apiError(401, 'ログインが必要です。', 'req-401', 'FG-AUTH-0001');
    const server = mockServer({
      'GET /api/v1/session': signedOut,
      'GET /api/v1/clients': () =>
        json(200, {
          items: [
            {
              name: 'gstn',
              target: 'windows-x86_64',
              version: '0.1.0',
              sha256: SHA,
              size: 2048,
              download_path: '/api/v1/clients/gstn/windows-x86_64/binary',
            },
          ],
        }),
    });
    await renderApp({ fetch: server.fetch, path: '/-/cli', lang: 'en' });
    expect(await screen.findByRole('heading', { level: 1, name: 'Use the CLI (gstn)' })).toBeTruthy();
    expect(await screen.findByTestId('cli-install-windows-x86_64')).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Sign in with the IoT portal' })).toBeNull();
    expect(server.unmatched).toEqual([]);
  });

  it('links the download page from the sign-in screen', async () => {
    const signedOut = () => apiError(401, 'ログインが必要です。', 'req-401', 'FG-AUTH-0001');
    const server = mockServer({ 'GET /api/v1/session': signedOut });
    await renderApp({ fetch: server.fetch, path: '/acme/x', lang: 'en' });
    const link = await screen.findByRole('link', { name: 'Download gstn (CLI) — no sign-in needed' });
    expect(link.getAttribute('href')).toBe('/-/cli');
  });

  it('says so when the server ships none, with no installer command', async () => {
    const server = mockServer(user());
    await renderApp({ fetch: server.fetch, path: PATH, lang: 'en' });
    expect(await screen.findByText('This server does not distribute gstn. Ask the administrator.')).toBeTruthy();
    expect(screen.queryByText(/install\.ps1/)).toBeNull();
    expect(screen.queryByText(/install\.sh/)).toBeNull();
  });

  it('shows the one-line installer of each shipped target with a copy button, before the direct download', async () => {
    const writeText = vi.fn(() => Promise.resolve());
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } });
    const item = (target: string) => ({
      name: 'gstn',
      target,
      version: '0.1.0+abc1234',
      sha256: SHA,
      size: 2048,
      download_path: `/api/v1/clients/gstn/${target}/binary`,
    });
    const server = mockServer(
      user({
        'GET /api/v1/clients': () => json(200, { items: [item('windows-x86_64'), item('linux-x86_64')] }),
      }),
    );
    await renderApp({ fetch: server.fetch, path: PATH, lang: 'en' });
    const section = (await screen.findByRole('heading', { name: 'Download the CLI (gstn)' })).closest('section');
    const scope = within(section as HTMLElement);
    const origin = window.location.origin;
    const ps = await scope.findByTestId('cli-install-windows-x86_64');
    expect(ps.textContent).toBe(`irm ${origin}/-/gstn/install.ps1 | iex`);
    expect(scope.getByTestId('cli-install-linux-x86_64').textContent).toBe(
      `curl -fsSL ${origin}/-/gstn/install.sh | sh`,
    );
    // The command and its copy button are grouped under their label.
    const group = scope.getByRole('group', { name: 'Windows (PowerShell)' });
    expect(within(group).getByTestId('cli-install-windows-x86_64')).toBe(ps);
    // Double-click first, then the one-line installer, then the direct download.
    const easy = scope.getByRole('heading', { name: 'Windows: download and double-click' });
    const install = scope.getByRole('heading', { name: 'Another way: install with one line' });
    const direct = scope.getByRole('heading', { name: 'Direct download' });
    expect(easy.compareDocumentPosition(install) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(install.compareDocumentPosition(direct) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(scope.getByRole('link', { name: 'Download for Windows (x86_64)' })).toBeTruthy();
    const easyLink = scope.getByRole('link', { name: 'Download gstn.exe (Windows)' });
    expect(easyLink.getAttribute('href')).toBe('/api/v1/clients/gstn/windows-x86_64/binary');
    expect(easyLink.hasAttribute('download')).toBe(true);
    expect(section?.textContent).toContain('Double-click the downloaded gstn.exe');
    // The unsigned exe: SmartScreen's "More info" → "Run anyway".
    const note = scope.getByRole('note').textContent;
    expect(note).toContain('More info');
    expect(note).toContain('Run anyway');
    fireEvent.click(scope.getByRole('button', { name: 'Copy the Windows (PowerShell) command' }));
    await waitFor(() => {
      expect(scope.getByText('Copied')).toBeTruthy();
    });
    expect(writeText).toHaveBeenCalledWith(`irm ${origin}/-/gstn/install.ps1 | iex`);
    expect(server.unmatched).toEqual([]);
  });

  it('builds the commands from the origin and knows no other target', () => {
    expect(installCommand('windows-x86_64', 'https://git.example.internal')).toBe(
      'irm https://git.example.internal/-/gstn/install.ps1 | iex',
    );
    expect(installCommand('linux-x86_64', 'http://10.0.0.5:3306')).toBe(
      'curl -fsSL http://10.0.0.5:3306/-/gstn/install.sh | sh',
    );
    expect(installCommand('macos-arm64', 'https://x')).toBeNull();
    expect(installCommand('toString', 'https://x')).toBeNull();
    const t = (key: string) => `[${key}]`;
    expect(installLabel('windows-x86_64', t)).toBe('[cli.installWindows]');
    expect(installLabel('macos-arm64', t)).toBeNull();
  });
});
