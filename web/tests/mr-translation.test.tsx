// The machine translation of a merge request (plan 23, ADR-0043): the
// original renders at once, the translation replaces it when ready with the
// 「機械翻訳 (AI)」 mark in words and a 原文 / 翻訳 switch; a pending field
// asks the worker once and polls with a growing wait; a translation is
// rendered by the same Markdown renderer (raw HTML never becomes an
// element) and nothing is sent because of its mentions. Synthetic data.
import { fireEvent, screen, waitFor } from '@testing-library/react';
import { describe, expect, it } from 'vitest';

import {
  TRANSLATION_POLL_MS,
  translatable,
  translationLang,
  translationPollInterval,
  type Translations,
} from '../src/api/translations';
import { pickText } from '../src/features/mr/Translation';
import type { Language } from '../src/i18n';
import { mockServer, type Handler } from './mock';
import { MR_API, MR_SCREENS, discussion, discussions, mr, mrRoutes, note, translations } from './mr-fixtures';
import { json, renderApp } from './render';

const VIEW = `${MR_SCREENS}/pull/3`;
const TR_API = `${MR_API}/3/translations`;
const REQ_API = `${MR_API}/3/translations/requests`;

function field(name: string, state: string, body: string | null = null) {
  return {
    field: name,
    state,
    source_lang: 'ja',
    body,
    model: body === null ? null : 'qwen3.8:27b',
    prompt_version: body === null ? null : 1,
    translated_at: body === null ? null : '2026-12-03T00:00:00Z',
  };
}

function body(fields: ReturnType<typeof field>[]): Translations {
  return translations({ enabled: true, fields });
}

async function open(answer: Handler, lang: Language = 'en', over: Record<string, Handler> = {}) {
  const server = mockServer(
    mrRoutes({
      [`GET ${MR_API}/3`]: () =>
        json(200, mr(3, { title: 'ログイン画面の不具合を直します', description: '説明の本文です。' })),
      [`GET ${TR_API}`]: answer,
      [`POST ${REQ_API}`]: () => json(200, { iid: 3, lang, queued: 2 }),
      ...over,
    }),
  );
  const view = await renderApp({ fetch: server.fetch, path: VIEW, lang });
  await screen.findByRole('heading', { level: 1 });
  return { server, view };
}

describe('translation: pure parts', () => {
  it('shows the translation only when ready and not asked for the original', () => {
    const data = body([field('title', 'ready', 'Fix the login screen'), field('description', 'pending')]);
    expect(pickText('title', '原文', data, false)).toEqual({
      text: 'Fix the login screen',
      translated: true,
      pending: false,
    });
    expect(pickText('title', '原文', data, true).text).toBe('原文');
    expect(pickText('description', '説明', data, false)).toEqual({
      text: '説明',
      translated: false,
      pending: true,
    });
    expect(pickText('note:9', 'n', data, false).translated).toBe(false);
    // An instance that does not translate: always the original.
    const off = translations({ fields: [field('title', 'ready', 'x')] }) as unknown as Translations;
    expect(pickText('title', '原文', off, false).text).toBe('原文');
    expect(translatable(off)).toBe(false);
    expect(translatable(body([field('title', 'same_language')]))).toBe(false);
    expect(translatable(data)).toBe(true);
  });

  it('polls only while pending, 5 s doubling to a minute', () => {
    const pending = body([field('title', 'pending')]);
    expect(translationPollInterval(pending, 1)).toBe(5000);
    expect(translationPollInterval(pending, 2)).toBe(10000);
    expect(translationPollInterval(pending, 9)).toBe(60000);
    expect(TRANSLATION_POLL_MS).toHaveLength(5);
    expect(translationPollInterval(body([field('title', 'ready', 'x')]), 1)).toBe(false);
    expect(translationPollInterval(undefined, 1)).toBe(false);
    expect(translationLang('ja')).toBe('ja');
    expect(translationLang('en-US')).toBe('en');
    expect(translationLang('fr')).toBeNull();
  });
});

describe('translation on the merge request screen', () => {
  it('replaces the original when ready, with the mark and the switch', async () => {
    await open(() =>
      json(200, body([field('title', 'ready', 'Fix the login screen bug'), field('description', 'ready', 'The description.')])),
    );
    expect(await screen.findByRole('heading', { level: 1, name: /Fix the login screen bug/ })).toBeTruthy();
    expect((await screen.findAllByTestId('translated-mark'))[0]?.textContent).toBe('Machine translation (AI)');
    expect(await screen.findByText('The description.')).toBeTruthy();
    const bar = await screen.findByTestId('translation-bar');
    expect(bar.textContent).toContain('machine translation (AI)');
    fireEvent.click(screen.getByRole('button', { name: 'Show original' }));
    expect(await screen.findByRole('heading', { level: 1, name: /ログイン画面の不具合を直します/ })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Show translation' }).getAttribute('aria-pressed')).toBe('true');
  });

  it('a pending field shows the original and asks the worker once', async () => {
    const { server } = await open(() => json(200, body([field('title', 'pending')])), 'en');
    await waitFor(() => {
      expect(server.to('POST', REQ_API)).toHaveLength(1);
    });
    expect(server.to('POST', REQ_API)[0]?.body).toEqual({ lang: 'en' });
    expect(screen.getByRole('heading', { level: 1, name: /ログイン画面の不具合を直します/ })).toBeTruthy();
    expect((await screen.findByTestId('translation-bar')).textContent).toContain('when the GPU is free');
    expect(screen.queryByTestId('translated-mark')).toBeNull();
  });

  it('the same language asks nothing and draws no line', async () => {
    const { server } = await open(() => json(200, body([field('title', 'same_language')])), 'ja');
    await waitFor(() => {
      expect(server.to('GET', TR_API).length).toBeGreaterThan(0);
    });
    expect(server.to('GET', TR_API)[0]?.query.get('lang')).toBe('ja');
    expect(screen.queryByTestId('translation-bar')).toBeNull();
    expect(server.to('POST', REQ_API)).toHaveLength(0);
  });

  it('a translation is Markdown, never raw HTML, and its mentions send nothing', async () => {
    const { server, view } = await open(() =>
      json(
        200,
        body([
          field('title', 'ready', 'Title <b>bold</b>'),
          field('description', 'ready', 'Hi @cy <img src="x" onerror="alert(1)"> closes #1'),
        ]),
      ),
    );
    await screen.findByRole('heading', { level: 1, name: /Title <b>bold<\/b>/ });
    expect(view.container.querySelector('h1 b')).toBeNull();
    await screen.findByText(/Hi @cy/);
    expect(view.container.querySelector('img[src="x"]')).toBeNull();
    const posts = server.calls.filter((c) => c.method !== 'GET');
    expect(posts).toHaveLength(0);
  });

  it('a note is translated in its thread', async () => {
    await open(
      () => json(200, body([field('title', 'same_language'), field('note:41', 'ready', 'Looks good to me.')])),
      'en',
      {
        [`GET ${MR_API}/3/discussions`]: () =>
          json(200, discussions([discussion(1, { notes: [note(41, '良いと思います。')] })])),
      },
    );
    expect(await screen.findByText('Looks good to me.')).toBeTruthy();
    expect(screen.queryByText('良いと思います。')).toBeNull();
  });
});
