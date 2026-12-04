// Connecting a PC (plan 24 P3, ADR-0044): the link gstn opens for the
// loopback consent, the user code of the device-code fallback, and the
// queries and mutations of the connection screens and the "connected PCs"
// settings tab. The server checks everything again; the checks here only
// let the page say "this link is broken" instead of sending it.
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';

import { ApiFailure, call, callNoContent } from './client';
import { useApi } from './context';
import type { components } from './schema.gen';

export type Pending = components['schemas']['PendingBody'];
export type Decided = components['schemas']['DecidedBody'];
export type Device = components['schemas']['DeviceBody'];

export const DEVICES_KEY = ['devices'];

/** The loopback hosts gstn may listen on (ADR-0044 §1): never another. */
export type LoopbackHost = '127.0.0.1' | '[::1]';

/** What gstn put in `/-/connect?…`. */
export interface ConsentLink {
  clientName: string;
  codeChallenge: string;
  redirectHost: LoopbackHost;
  redirectPort: number;
  state: string;
}

const STATE = /^[A-Za-z0-9._~-]{1,128}$/;
const CHALLENGE = /^[A-Za-z0-9_-]{43}$/;
const PORT = /^[1-9][0-9]{3,4}$/;
// Control and invisible format characters (the server refuses them too).
const HIDDEN = /[\p{Cc}\p{Cf}]/u;
export const CLIENT_NAME_MAX = 80;

/** The consent link, or `null` when anything is missing or malformed. */
export function parseConsentLink(search: URLSearchParams): ConsentLink | null {
  const port = search.get('redirect_port') ?? '';
  const state = search.get('state') ?? '';
  const challenge = search.get('code_challenge') ?? '';
  const name = (search.get('client_name') ?? '').trim();
  const host = search.get('redirect_host') ?? '127.0.0.1';
  if (!PORT.test(port)) return null;
  const redirectPort = Number(port);
  if (redirectPort < 1024 || redirectPort > 65535) return null;
  if (!STATE.test(state) || !CHALLENGE.test(challenge)) return null;
  const length = Array.from(name).length;
  if (length === 0 || length > CLIENT_NAME_MAX || HIDDEN.test(name)) return null;
  if (host !== '127.0.0.1' && host !== '[::1]') return null;
  return { clientName: name, codeChallenge: challenge, redirectHost: host, redirectPort, state };
}

/** Where "cancel" goes: gstn's own listener, told `access_denied`
 * (nothing is written on the server). Only the loopback, never a host from
 * the link. */
export function cancelUrl(link: ConsentLink): string {
  const state = encodeURIComponent(link.state);
  return `http://${link.redirectHost}:${link.redirectPort}/callback?error=access_denied&state=${state}`;
}

/** The server's redirect is followed only to the loopback port the page
 * showed (defense in depth: the server builds it the same way). */
export function isLoopbackRedirect(url: string, link: ConsentLink): boolean {
  return url.startsWith(`http://${link.redirectHost}:${link.redirectPort}/callback?`);
}

export const USER_CODE_ALPHABET = 'BCDFGHJKLMNPQRSTVWXZ';

/** `XXXX-XXXX` from what the person typed (case, `-` and spaces ignored),
 * or `null` when it is not 8 letters of the code alphabet. */
export function normalizeUserCode(input: string): string | null {
  const letters = input.toUpperCase().replace(/[\s-]/g, '');
  if (letters.length !== 8) return null;
  for (const c of letters) if (!USER_CODE_ALPHABET.includes(c)) return null;
  return `${letters.slice(0, 4)}-${letters.slice(4)}`;
}

/** The consent: POST, then the page leaves for gstn's loopback listener.
 * The navigation is the mutation's own `onSuccess` (it runs even when the
 * page re-rendered or remounted meanwhile). A redirect to anywhere but the
 * port the page showed is never followed: it fails as `unexpected` with the
 * answer's request id (`x-request-id`), so it can be found in the logs. */
export function useApproveLoopback() {
  const api = useApi();
  return useMutation({
    mutationFn: async (link: ConsentLink) => {
      let requestId: string | null = null;
      const answer = await call(async () => {
        const result = await api.POST('/api/v1/user/device-connections/loopback', {
          body: {
            client_name: link.clientName,
            code_challenge: link.codeChallenge,
            redirect_host: link.redirectHost,
            redirect_port: link.redirectPort,
            state: link.state,
          },
        });
        requestId = result.response.headers.get('x-request-id');
        return result;
      });
      if (!isLoopbackRedirect(answer.redirect_url, link)) {
        throw new ApiFailure({ kind: 'unexpected', status: 200, requestId });
      }
      return answer.redirect_url;
    },
    onSuccess: (url) => {
      api.assign(url);
    },
  });
}

export function usePending(userCode: string | null) {
  const api = useApi();
  return useQuery({
    queryKey: ['device-pending', userCode],
    enabled: userCode !== null,
    // A user code is looked up once per entry: every failed lookup counts
    // against the person's limit (FG-WEB-0010).
    staleTime: Infinity,
    retry: false,
    queryFn: ({ signal }) =>
      call(() =>
        api.GET('/api/v1/user/device-connections/pending', {
          signal,
          params: { query: { user_code: userCode ?? '' } },
        }),
      ),
  });
}

export function useDecide() {
  const api = useApi();
  return useMutation({
    mutationFn: (body: { userCode: string; approve: boolean; confirmOtherAddress: boolean }) =>
      call(() =>
        api.POST('/api/v1/user/device-connections/decide', {
          body: {
            user_code: body.userCode,
            decision: body.approve ? 'approve' : 'deny',
            confirm_other_address: body.confirmOtherAddress,
          },
        }),
      ),
  });
}

export function useDevices() {
  const api = useApi();
  return useQuery({
    queryKey: DEVICES_KEY,
    queryFn: ({ signal }) => call(() => api.GET('/api/v1/user/devices', { signal })),
  });
}

export function useRevokeDevice() {
  const api = useApi();
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (id: number) =>
      callNoContent(() => api.DELETE('/api/v1/user/devices/{id}', { params: { path: { id } } })),
    onSuccess: () => queryClient.invalidateQueries({ queryKey: DEVICES_KEY }),
  });
}
