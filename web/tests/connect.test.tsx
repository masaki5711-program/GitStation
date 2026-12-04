// Plan 24 P3 (ADR-0044): connecting a PC — the loopback consent gstn opens
// (PC name and port shown, one armed press, POST, back to the loopback
// only; cancel writes nothing), the device-code entry (the requested
// address, the second confirmation when it differs or is unknown) and the
// "connected PCs" settings tab (list, disconnect). Synthetic data only;
// addresses are RFC 5737.
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { cancelUrl, normalizeUserCode, parseConsentLink } from '../src/api/devices';
import { ARM_DELAY_MS, ARM_GAP_MS, eventTrust } from '../src/pages/confirm/useArmed';
import { apiError, mockServer, signedIn, type Handler } from './mock';
import { json, renderApp } from './render';

const CHALLENGE = 'E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM';
const CONSENT = `/-/connect?redirect_port=53700&state=st-1&code_challenge=${CHALLENGE}&client_name=laptop-07`;
const LOOPBACK = '/api/v1/user/device-connections/loopback';
const PENDING = '/api/v1/user/device-connections/pending';
const DECIDE = '/api/v1/user/device-connections/decide';

beforeEach(() => {
  vi.spyOn(eventTrust, 'check').mockReturnValue(true);
  vi.spyOn(document, 'hasFocus').mockReturnValue(true);
  vi.useFakeTimers();
  Object.assign(globalThis, { jest: { advanceTimersByTime: (ms: number) => vi.advanceTimersByTime(ms) } });
});
afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  Reflect.deleteProperty(globalThis, 'jest');
});

const advance = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));

/** Wait out the arming delay, arm the button with a pointer-down, let the gap pass, press. */
async function armAndPress(button: HTMLElement) {
  await advance(ARM_DELAY_MS);
  act(() => {
    button.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true }));
  });
  await advance(ARM_GAP_MS);
  fireEvent.click(button);
}

async function open(path: string, table: Record<string, Handler>, lang: 'en' | 'ja' = 'en') {
  const server = mockServer({ ...signedIn(), ...table });
  const assign = vi.fn();
  await renderApp({ fetch: server.fetch, path, lang, assign });
  return { server, assign };
}

describe('the consent link and the user code', () => {
  it('accepts only a complete, well-formed loopback link', () => {
    const link = parseConsentLink(new URLSearchParams(CONSENT.split('?')[1]));
    expect(link).toEqual({
      clientName: 'laptop-07',
      codeChallenge: CHALLENGE,
      redirectHost: '127.0.0.1',
      redirectPort: 53700,
      state: 'st-1',
    });
    const bad = (q: string) => parseConsentLink(new URLSearchParams(q));
    const base = `state=s&code_challenge=${CHALLENGE}&client_name=pc`;
    expect(bad(`redirect_port=80&${base}`)).toBeNull();
    expect(bad(`redirect_port=70000&${base}`)).toBeNull();
    expect(bad(`redirect_port=5370x&${base}`)).toBeNull();
    expect(bad(`redirect_port=53700&${base}&redirect_host=evil.example`)).toBeNull();
    expect(bad(`redirect_port=53700&${base}&redirect_host=localhost`)).toBeNull();
    expect(bad(`redirect_port=53700&state=a%20b&code_challenge=${CHALLENGE}&client_name=pc`)).toBeNull();
    expect(bad(`redirect_port=53700&state=s&code_challenge=short&client_name=pc`)).toBeNull();
    expect(bad(`redirect_port=53700&state=s&code_challenge=${CHALLENGE}&client_name=a%E2%80%AEb`)).toBeNull();
    expect(bad(`redirect_port=53700&state=s&code_challenge=${CHALLENGE}`)).toBeNull();
    expect(bad(`redirect_port=53700&${base}&redirect_host=%5B%3A%3A1%5D`)?.redirectHost).toBe('[::1]');
    if (link === null) throw new Error('link');
    expect(cancelUrl(link)).toBe('http://127.0.0.1:53700/callback?error=access_denied&state=st-1');
  });

  it('normalizes a typed user code and refuses anything else', () => {
    expect(normalizeUserCode('bcdf ghjk')).toBe('BCDF-GHJK');
    expect(normalizeUserCode('BCDF-GHJK')).toBe('BCDF-GHJK');
    expect(normalizeUserCode('ABCD-EFGH')).toBeNull(); // vowels
    expect(normalizeUserCode('BCDF-GHJ')).toBeNull();
    expect(normalizeUserCode('BCDF-GHJ1')).toBeNull();
  });
});

describe('the loopback consent', () => {
  it('shows the PC name and port, and one armed press approves and returns to the loopback', async () => {
    const { server, assign } = await open(CONSENT, {
      [`POST ${LOOPBACK}`]: () =>
        json(200, { redirect_url: 'http://127.0.0.1:53700/callback?code=fga_x&state=st-1' }),
    });
    const button = await screen.findByRole('button', { name: 'Connect' });
    expect(screen.getByTestId('connect-pc-name').textContent).toBe('laptop-07');
    expect(screen.getByTestId('connect-port').textContent).toBe('127.0.0.1:53700');
    // No navigation around a consent.
    expect(screen.queryByRole('navigation')).toBeNull();
    // Pressed before the wait: nothing is sent.
    fireEvent.click(button);
    expect(server.to('POST', LOOPBACK)).toHaveLength(0);
    await armAndPress(button);
    await screen.findByRole('heading', { name: 'Connected' });
    const sent = server.to('POST', LOOPBACK);
    expect(sent).toHaveLength(1);
    expect(sent[0]?.body).toEqual({
      client_name: 'laptop-07',
      code_challenge: CHALLENGE,
      redirect_host: '127.0.0.1',
      redirect_port: 53700,
      state: 'st-1',
    });
    expect(assign).toHaveBeenCalledWith('http://127.0.0.1:53700/callback?code=fga_x&state=st-1');
    // One consent only: nothing left to press.
    expect(screen.queryByRole('button', { name: 'Connect' })).toBeNull();
  });

  it('never follows a redirect to another place than the port it showed', async () => {
    const { assign } = await open(CONSENT, {
      [`POST ${LOOPBACK}`]: () =>
        json(200, { redirect_url: 'https://evil.example/callback?code=fga_x' }, { 'x-request-id': 'req-redir-1' }),
    });
    await armAndPress(await screen.findByRole('button', { name: 'Connect' }));
    await screen.findByRole('alert');
    expect(assign).not.toHaveBeenCalled();
    // The answer's request id goes with the notice (to find it in the logs).
    expect(screen.getByTestId('request-id').textContent).toBe('req-redir-1');
  });

  it('cancel writes nothing and tells gstn access_denied', async () => {
    const { server, assign } = await open(CONSENT, {});
    fireEvent.click(await screen.findByRole('button', { name: 'Cancel' }));
    expect(assign).toHaveBeenCalledWith('http://127.0.0.1:53700/callback?error=access_denied&state=st-1');
    expect(server.to('POST', LOOPBACK)).toHaveLength(0);
    expect(screen.getByRole('heading', { name: 'Canceled' })).toBeTruthy();
  });

  it('shows the server message and request id when the approval fails', async () => {
    await open(CONSENT, {
      [`POST ${LOOPBACK}`]: () => apiError(400, 'The PC name is not valid.', 'req-conn-1'),
    });
    await armAndPress(await screen.findByRole('button', { name: 'Connect' }));
    expect(await screen.findByText('The PC name is not valid.')).toBeTruthy();
    expect(screen.getByTestId('request-id').textContent).toBe('req-conn-1');
  });

  it('says a broken link is broken, in Japanese too', async () => {
    await open('/-/connect?redirect_port=1', {}, 'ja');
    expect(await screen.findByRole('heading', { name: 'このリンクは使えません' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: '接続する' })).toBeNull();
  });
});

const pending = (over: Record<string, unknown> = {}) =>
  json(200, {
    client_name: 'build-pc-01',
    requested_ip: '192.0.2.3',
    address_differs: false,
    expires_at: '2026-12-05T10:10:00Z',
    ...over,
  });

describe('the device-code entry', () => {
  it('looks up the typed code and approves it', async () => {
    const { server } = await open('/-/connect/device', {
      [`GET ${PENDING}`]: () => pending(),
      [`POST ${DECIDE}`]: () => json(200, { state: 'approved', address_differs: false }),
    });
    const input = await screen.findByLabelText('Code');
    fireEvent.change(input, { target: { value: 'aeio' } });
    fireEvent.click(screen.getByRole('button', { name: 'Next' }));
    expect(await screen.findByText(/8-letter code the PC shows \(it has no vowels/)).toBeTruthy();
    expect(server.to('GET', PENDING)).toHaveLength(0);
    fireEvent.change(input, { target: { value: 'bcdf ghjk' } });
    fireEvent.click(screen.getByRole('button', { name: 'Next' }));
    const button = await screen.findByRole('button', { name: 'Connect' });
    expect(server.to('GET', PENDING)[0]?.query.get('user_code')).toBe('BCDF-GHJK');
    expect(screen.getByTestId('connect-pc-name').textContent).toBe('build-pc-01');
    expect(screen.getByTestId('connect-address').textContent).toBe('192.0.2.3');
    await armAndPress(button);
    await screen.findByRole('heading', { name: 'Connected' });
    expect(server.to('POST', DECIDE)[0]?.body).toEqual({
      user_code: 'BCDF-GHJK',
      decision: 'approve',
      confirm_other_address: false,
    });
  });

  it('does not look up a malformed ?user_code= on load', async () => {
    const { server } = await open('/-/connect/device?user_code=AAAA', {});
    const input = await screen.findByLabelText('Code');
    expect((input as HTMLInputElement).value).toBe('AAAA');
    expect(server.to('GET', PENDING)).toHaveLength(0);
  });

  it('needs the explicit confirmation when the address differs or is unknown', async () => {
    const { server } = await open('/-/connect/device?user_code=BCDF-GHJK', {
      [`GET ${PENDING}`]: () => pending({ requested_ip: null, address_differs: true }),
      [`POST ${DECIDE}`]: () => json(200, { state: 'approved', address_differs: true }),
    });
    const button = await screen.findByRole('button', { name: 'Connect' });
    expect(screen.getByTestId('connect-address').textContent).toBe('Unknown');
    const note = screen.getByRole('note');
    expect(within(note).getByText('Where this PC asked from cannot be confirmed.')).toBeTruthy();
    await armAndPress(button);
    expect(server.to('POST', DECIDE)).toHaveLength(0);
    expect(screen.getByText('Tick the confirmation first.')).toBeTruthy();
    fireEvent.click(within(note).getByRole('checkbox', { name: 'I confirm this is my own PC' }));
    await armAndPress(button);
    await screen.findByRole('heading', { name: 'Connected' });
    expect(server.to('POST', DECIDE)[0]?.body).toMatchObject({ decision: 'approve', confirm_other_address: true });
  });

  it('denies without the confirmation', async () => {
    const { server } = await open('/-/connect/device?user_code=BCDF-GHJK', {
      [`GET ${PENDING}`]: () => pending({ address_differs: true }),
      [`POST ${DECIDE}`]: () => json(200, { state: 'denied', address_differs: true }),
    });
    fireEvent.click(await screen.findByRole('button', { name: 'Deny' }));
    await screen.findByRole('heading', { name: 'Denied' });
    expect(server.to('POST', DECIDE)[0]?.body).toMatchObject({ decision: 'deny' });
  });

  it('shows an unknown code with its request id and lets the person type again', async () => {
    await open('/-/connect/device?user_code=BCDF-GHJK', {
      [`GET ${PENDING}`]: () => apiError(400, 'This code is not valid. Check it on the PC.', 'req-dev-9'),
    });
    expect(await screen.findByText('This code is not valid. Check it on the PC.')).toBeTruthy();
    expect(screen.getByTestId('request-id').textContent).toBe('req-dev-9');
    fireEvent.click(screen.getByRole('button', { name: 'Enter another code' }));
    expect(await screen.findByLabelText('Code')).toBeTruthy();
  });
});

describe('connected PCs in the settings', () => {
  const settings = (devices: unknown[], over: Record<string, Handler> = {}) => ({
    'GET /api/v1/namespaces/resolve': () =>
      json(200, { canonical_path: 'taro', kind: 'user', moved: false, namespace_id: 55, user_id: 5 }),
    'GET /api/v1/user/devices': () => json(200, { items: devices }),
    ...over,
  });
  const device = (over: Record<string, unknown> = {}) => ({
    id: 4,
    name: 'laptop-07',
    created_at: '2026-12-01T09:00:00Z',
    last_seen_at: null,
    revoked_at: null,
    active_tokens: 2,
    ...over,
  });

  it('lists the PCs and disconnects one after the confirmation', async () => {
    vi.useRealTimers();
    let gone = false;
    const { server } = await open(
      '/taro/-/settings?tab=devices',
      settings([device(), device({ id: 5, name: 'old-pc', revoked_at: '2026-12-02T09:00:00Z' })], {
        'GET /api/v1/user/devices': () =>
          json(200, { items: gone ? [] : [device(), device({ id: 5, name: 'old-pc', revoked_at: '2026-12-02T09:00:00Z' })] }),
        'DELETE /api/v1/user/devices/4': () => {
          gone = true;
          return new Response(null, { status: 204 });
        },
      }),
    );
    expect(await screen.findByRole('rowheader', { name: 'laptop-07' })).toBeTruthy();
    expect(screen.getAllByText('Never')).toHaveLength(2);
    // A disconnected PC has nothing to press.
    expect(screen.queryByRole('button', { name: 'Disconnect old-pc' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Disconnect laptop-07' }));
    const dialog = await screen.findByRole('dialog');
    expect(within(dialog).getByText(/gstn and Claude Code on laptop-07 stop working/)).toBeTruthy();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Disconnect this PC' }));
    await waitFor(() => {
      expect(server.to('DELETE', '/api/v1/user/devices/4')).toHaveLength(1);
    });
    expect(await screen.findByText('No PC is connected.')).toBeTruthy();
  });

  it('says how to connect one when there is none', async () => {
    vi.useRealTimers();
    await open('/taro/-/settings?tab=devices', settings([]), 'ja');
    expect(await screen.findByText('接続している PC はありません。')).toBeTruthy();
    expect(screen.getByText('gstn setup')).toBeTruthy();
    expect(screen.getByRole('link', { name: '接続している PC' }).getAttribute('aria-current')).toBe('page');
  });
});
