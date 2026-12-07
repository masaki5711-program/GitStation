// Plan 16 §11.2 P1: "部品を作る" — a person writes a part in the browser.
// The named tests: the check runs once after the typing stops and writes
// nothing (its verdict, problems and the files the server would write are
// shown and read aloud); publishing sends the draft to the caller's own
// namespace; editing reads the latest version back and bumps the version
// with the kind kept; a refusal shows the server message and request id.
import axe from 'axe-core';
import { fireEvent, screen, waitFor, within } from '@testing-library/react';
import { describe, expect, it } from 'vitest';

import { bumpPatch, splitFrontMatter } from '../src/api/marketplace';
import { marketRoutes, version } from './marketplace-fixtures';
import { apiError, mockServer, SESSION, type Handler } from './mock';
import { json, renderApp } from './render';

const CHECK = '/api/v1/community-parts/drafts/check';
const AUTHOR = '/api/v1/community-parts/taro/notes/author';
const PART = '/api/v1/community-parts/taro/notes';
const SKILL = '---\nname: notes\ndescription: Keep notes short\n---\n# Notes\n\nWrite less.\n';

async function violations(root: HTMLElement): Promise<string[]> {
  const result = await axe.run(root, {
    runOnly: { type: 'tag', values: ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'] },
    rules: { 'color-contrast': { enabled: false }, region: { enabled: false } },
  });
  return result.violations.map((v) => `${v.id}: ${v.help} (${v.nodes.map((n) => n.target.join(' ')).join(', ')})`);
}

const published = version({
  slug: '@taro/notes',
  kind: 'skill',
  version: '1.0.0',
  channel: 'beta',
  tier: 'community',
  owner_user_id: 5,
  owner_username: 'taro',
  ci_pipeline_id: null,
  tag: 'notes/v1.0.0',
  source_project_id: 77,
  source_sha: 'a'.repeat(40),
});

function verdict(problems: { error_code: string; reason: string; subject: string | null; message: string }[]) {
  return json(200, {
    slug: '@taro/notes',
    publishable: problems.length === 0,
    digest: problems.length === 0 ? `sha256:${'0'.repeat(64)}` : null,
    files: [
      { path: 'part.toml', content: 'slug = "@taro/notes"\n' },
      { path: '.claude/skills/notes/SKILL.md', content: SKILL },
    ],
    problems,
  });
}

async function openAuthor(over: Record<string, Handler>, path = '/-/marketplace/-/author') {
  const server = mockServer(marketRoutes('developer', over));
  const view = await renderApp({ fetch: server.fetch, path, lang: 'ja' });
  await screen.findByRole('heading', { level: 1, name: '部品を作る' });
  return { server, ...view };
}

function fill(fields: { name?: string; description?: string; body?: string; version?: string }) {
  if (fields.name !== undefined) fireEvent.change(screen.getByLabelText('部品の名前'), { target: { value: fields.name } });
  if (fields.description !== undefined)
    fireEvent.change(screen.getByLabelText('説明（1 行）'), { target: { value: fields.description } });
  if (fields.body !== undefined) fireEvent.change(screen.getByLabelText('本文（Markdown）'), { target: { value: fields.body } });
  if (fields.version !== undefined) fireEvent.change(screen.getByLabelText('版'), { target: { value: fields.version } });
}

describe('part authoring helpers', () => {
  it('reads the narrow front matter back and bumps the patch version', () => {
    expect(splitFrontMatter(SKILL)).toEqual({ description: 'Keep notes short', body: '# Notes\n\nWrite less.\n' });
    expect(splitFrontMatter('---\r\ndescription: Do\r\n---\r\nx\r\n')).toEqual({ description: 'Do', body: 'x\n' });
    expect(splitFrontMatter('no front matter')).toEqual({ description: '', body: 'no front matter' });
    expect(bumpPatch('1.2.9')).toBe('1.2.10');
    expect(bumpPatch('v1')).toBeNull();
  });
});

describe('part authoring: the screen', () => {
  it('the check runs once after the typing stops and shows what the server would write', async () => {
    const { server } = await openAuthor({ [`POST ${CHECK}`]: () => verdict([]) });
    expect(screen.getByText('入力が揃うと、公開できるかをここで確かめます。')).toBeTruthy();
    fill({ name: 'notes', description: 'Keep notes short', body: '# Notes\n\nWrite' });
    fill({ body: '# Notes\n\nWrite less.\n' });
    expect(await screen.findByText('@taro/notes として公開できます。', {}, { timeout: 3000 })).toBeTruthy();
    // Only the settled draft was sent.
    expect(server.to('POST', CHECK)).toHaveLength(1);
    expect(server.to('POST', CHECK)[0]?.body).toEqual({
      kind: 'skill',
      name: 'notes',
      description: 'Keep notes short',
      body: '# Notes\n\nWrite less.\n',
      version: '1.0.0',
    });
    expect(screen.getByText('.claude/skills/notes/SKILL.md')).toBeTruthy();
    // Nothing is published by checking.
    expect(server.to('POST', AUTHOR)).toHaveLength(0);
    expect(await violations(document.body)).toEqual([]);
  });

  it('the problems of the check are listed in words with their code', async () => {
    await openAuthor({
      [`POST ${CHECK}`]: () =>
        verdict([
          {
            error_code: 'FG-AGENT-0018',
            reason: 'community_destructive_instruction',
            subject: 'force_push line 3',
            message: 'コミュニティの部品に入れられないものがあります。',
          },
        ]),
    });
    fill({ name: 'notes', description: 'Keep notes short', body: 'git push --force origin main\n' });
    const list = await screen.findByRole('list', { name: '公開できない理由' }, { timeout: 3000 });
    expect(within(list).getByText('community_destructive_instruction')).toBeTruthy();
    expect(within(list).getByText('FG-AGENT-0018')).toBeTruthy();
    expect(screen.getByText('このままでは公開できません（1 件）。直してください。')).toBeTruthy();
  });

  it('publishing sends the draft to the caller’s own namespace and shows where it went', async () => {
    const { server } = await openAuthor({
      [`POST ${CHECK}`]: () => verdict([]),
      [`POST ${AUTHOR}`]: () =>
        json(201, {
          version: { version: published, files: [] },
          project_path: 'taro/agent-parts',
          project_id: 77,
          commit: 'a'.repeat(40),
          tag: 'notes/v1.0.0',
          repository_created: true,
          resumed: false,
        }),
    });
    fireEvent.click(screen.getByRole('button', { name: '公開する' }));
    expect(await screen.findAllByText('説明を入力してください。')).not.toHaveLength(0);
    expect(server.to('POST', AUTHOR)).toHaveLength(0);
    fireEvent.change(screen.getByLabelText('種類'), { target: { value: 'command' } });
    fill({ name: 'notes', description: 'Keep notes short', body: 'Write less.\n' });
    fireEvent.click(screen.getByRole('button', { name: '公開する' }));
    await waitFor(() => {
      expect(server.to('POST', AUTHOR)).toHaveLength(1);
    });
    const post = server.to('POST', AUTHOR)[0];
    expect(post?.body).toEqual({ kind: 'command', description: 'Keep notes short', body: 'Write less.\n', version: '1.0.0' });
    expect(post?.headers.get('X-GitStation-CSRF')).toBe(SESSION.csrf_token);
    const status = await screen.findByText('taro/agent-parts にタグ notes/v1.0.0 として保存しました。');
    expect(status).toBeTruthy();
    expect(screen.getByRole('link', { name: '部品のページを開く' }).getAttribute('href')).toBe('/-/marketplace/%40taro%2Fnotes');
  });

  it('editing reads the latest version back, keeps the kind and bumps the version', async () => {
    const { server } = await openAuthor(
      {
        [`GET ${PART}`]: () => json(200, { slug: '@taro/notes', versions: [published] }),
        'GET /api/v1/projects/77/repository/blob': (c) => {
          expect(c.query.get('ref')).toBe('a'.repeat(40));
          expect(c.query.get('path')).toBe('notes/.claude/skills/notes/SKILL.md');
          return json(200, {
            binary: false,
            content: SKILL,
            mode: '100644',
            name: 'SKILL.md',
            oid: 'b',
            path: 'notes/.claude/skills/notes/SKILL.md',
            ref: { type: 'commit', name: 'a'.repeat(40), full_name: null, commit: 'a'.repeat(40) },
            size: SKILL.length,
            truncated: false,
            type: 'blob',
          });
        },
        [`POST ${CHECK}`]: () => verdict([]),
        [`POST ${AUTHOR}`]: () => apiError(409, 'この版はもう公開されています。', 'req-dup-1', 'FG-AGENT-0012'),
      },
      '/-/marketplace/-/author?name=notes',
    );
    expect(await screen.findByText(/@taro\/notes（スキル）の新しい版 1\.0\.1 を作ります。/)).toBeTruthy();
    expect(screen.queryByLabelText('種類')).toBeNull();
    expect(screen.getByLabelText<HTMLInputElement>('説明（1 行）').value).toBe('Keep notes short');
    expect(screen.getByLabelText<HTMLTextAreaElement>('本文（Markdown）').value).toBe('# Notes\n\nWrite less.\n');
    expect(screen.getByLabelText<HTMLInputElement>('版').value).toBe('1.0.1');
    fireEvent.click(screen.getByRole('button', { name: '公開する' }));
    await waitFor(() => {
      expect(server.to('POST', AUTHOR)).toHaveLength(1);
    });
    expect(server.to('POST', AUTHOR)[0]?.body).toMatchObject({ kind: 'skill', version: '1.0.1' });
    expect(await screen.findByText('この版はもう公開されています。')).toBeTruthy();
    expect(screen.getByText('req-dup-1')).toBeTruthy();
  });

  it('the catalog links to the screen', async () => {
    const server = mockServer(marketRoutes('developer'));
    await renderApp({ fetch: server.fetch, path: '/-/marketplace', lang: 'ja' });
    const link = await screen.findByRole('link', { name: '部品を作る' });
    expect(link.getAttribute('href')).toBe('/-/marketplace/-/author');
  });
});
