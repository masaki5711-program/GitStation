// The machine translation of documents and wiki pages (plan 23 phase 2,
// ADR-0043 Amendment 2026-12-18): sections matched by heading, the answer
// about another commit ignored, the mark in words and the 原文 / 翻訳 switch,
// the spec note, a too-large document said so, a person's translation not
// replaced, a pending one asked for once. Synthetic data.
import { fireEvent, screen, waitFor } from '@testing-library/react';
import { describe, expect, it } from 'vitest';

import type { SourceTranslations } from '../src/api/translations';
import { forCommit, matchSections, shownBody, splitHeading } from '../src/features/SourceTranslation';
import { mockServer, type Handler } from './mock';
import { repoRoutes } from './repo-fixtures';
import { json, renderApp } from './render';

const C = 'a'.repeat(40);
const API = '/api/v1/projects/7/documents';
const TR = `${API}/RA-1/machine-translation`;

const DOC = {
  version: 1,
  ref: { type: 'branch', name: 'main', full_name: 'refs/heads/main', commit: C },
  path: 'safety/RA-1.md',
  lang: null,
  translations: [],
  id: 'RA-1',
  doctype: 'safety.risk-assessment',
  title: 'Synthetic assessment',
  owner: null,
  classification: 'internal',
  fields: [],
  sections: [
    {
      heading: '範囲',
      line: 7,
      pieces: [{ type: 'text', line: 9, markdown: 'ベルトの幅は 12 mm。', display: 'ベルトの幅は 12 mm。', block: null }],
    },
    {
      heading: '危険',
      line: 12,
      pieces: [{ type: 'text', line: 13, markdown: '手が挟まる。', display: '手が挟まる。', block: null }],
    },
  ],
  refs: [],
  problems: [],
  problem_count: 0,
  incomplete: null,
};

function field(n: number, heading: string | null, state: string, body: string | null = null) {
  return {
    field: `doc:RA-1#${n}`,
    heading,
    state,
    source_lang: 'ja',
    body,
    model: body === null ? null : 'qwen4:9b',
    prompt_version: body === null ? null : 1,
    translated_at: body === null ? null : '2026-12-18T00:00:00Z',
  };
}

function answer(fields: ReturnType<typeof field>[], over: Partial<SourceTranslations> = {}): SourceTranslations {
  return {
    lang: 'en',
    enabled: true,
    label: '機械翻訳 (AI) / Machine translation (AI)',
    path: 'safety/RA-1.md',
    commit: C,
    human: false,
    fields,
    ...over,
  };
}

async function open(tr: Handler, over: Record<string, Handler> = {}) {
  const server = mockServer(
    repoRoutes({
      [`GET ${API}/RA-1`]: () => json(200, DOC),
      [`GET ${API}/RA-1/referenced-by`]: () =>
        json(200, { ref: DOC.ref, id: 'RA-1', block: null, referrers: [], total: 0, next_after: null, incomplete: null }),
      [`GET ${TR}`]: tr,
      [`POST ${TR}`]: () => json(200, { lang: 'en', queued: 1 }),
      ...over,
    }),
  );
  const view = await renderApp({ fetch: server.fetch, path: '/acme/forge-web/-/documents/RA-1', lang: 'en' });
  await screen.findByRole('heading', { level: 1 });
  return { server, view };
}

describe('source translation: pure parts', () => {
  it('pairs sections by heading in order and ignores another commit', () => {
    const fields = [field(0, '範囲', 'ready', '## Scope\n\nThe belt is 12 mm wide.'), field(1, '危険', 'pending')];
    const m = matchSections(DOC.sections, fields);
    expect(m.map((f) => f?.field)).toEqual(['doc:RA-1#0', 'doc:RA-1#1']);
    expect(matchSections([{ heading: 'other' }], fields)).toEqual([undefined]);
    const data = answer(fields);
    expect(forCommit(data, C)).toBe(data);
    expect(forCommit(data, 'b'.repeat(40))).toBeUndefined();
    expect(shownBody({ data, showOriginal: false }, m[0])).toContain('12 mm');
    expect(shownBody({ data, showOriginal: true }, m[0])).toBeNull();
    expect(shownBody({ data, showOriginal: false }, m[1])).toBeNull();
    expect(shownBody({ data: answer(fields, { human: true }), showOriginal: false }, m[0])).toBeNull();
    expect(splitHeading('## Scope\n\nText')).toEqual({ heading: 'Scope', rest: '\nText' });
    expect(splitHeading('Text only')).toEqual({ heading: null, rest: 'Text only' });
  });
});

describe('the document screen', () => {
  it('shows ready sections translated with the mark, the spec note and the switch', async () => {
    await open(() => json(200, answer([field(0, '範囲', 'ready', '## Scope\n\nThe belt is 12 mm wide.'), field(1, '危険', 'ready', '## Hazards\n\nA hand is caught.')])));
    expect(await screen.findByText('The belt is 12 mm wide.')).toBeTruthy();
    expect(screen.getAllByTestId('translated-mark')).toHaveLength(2);
    expect(screen.getByRole('heading', { level: 2, name: 'Scope' })).toBeTruthy();
    expect(screen.getByTestId('spec-translation-note').textContent).toContain('Numbers and units were checked');
    fireEvent.click(screen.getByRole('button', { name: 'Show original' }));
    expect(await screen.findByText('ベルトの幅は 12 mm。')).toBeTruthy();
    expect(screen.queryByTestId('translated-mark')).toBeNull();
  });

  it('keeps the original for another commit, a person translation, and says too large', async () => {
    await open(() => json(200, answer([field(0, '範囲', 'ready', 'The belt.')], { commit: 'b'.repeat(40) })));
    expect(await screen.findByText('ベルトの幅は 12 mm。')).toBeTruthy();
    expect(screen.queryByTestId('source-translation-bar')).toBeNull();
    screen.getByRole('heading', { level: 1 });
  });

  it('says a too-large document is not translated', async () => {
    await open(() => json(200, answer([field(0, null, 'too_large')])));
    expect((await screen.findByTestId('source-translation-bar')).textContent).toContain('too large');
    expect(screen.getByText('ベルトの幅は 12 mm。')).toBeTruthy();
  });

  it('asks once for a pending translation', async () => {
    const { server } = await open(() => json(200, answer([field(0, '範囲', 'pending')])));
    await waitFor(() => {
      expect(server.calls.filter((c) => c.method === 'POST' && c.path === TR)).toHaveLength(1);
    });
    expect((await screen.findByTestId('source-translation-bar')).textContent).toContain('GPU is free');
  });
});
