// The content translation of a merge request (plan 23, ADR-0043):
// `GET …/translations?lang=` (read like the merge request) and a person's
// `POST …/translations/requests`. The screen shows the original at once and
// the translation when it is ready; a translation is Markdown like the
// source and goes through the same sanitized renderer (never raw HTML).
// Nothing reads a translation to decide anything.
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';

import { call } from './client';
import { useApi } from './context';
import type { components } from './schema.gen';

type S = components['schemas'];
export type Translations = S['TranslationsBody'];
export type TranslationField = S['TranslationFieldBody'];
export type TranslationLang = 'ja' | 'en' | 'id';

/** The waits between reads while a field is pending (ms): 5 s doubling to
 * one minute (the worker translates only while the GPU is idle). */
export const TRANSLATION_POLL_MS = [5000, 10000, 20000, 40000, 60000] as const;

export const translationKeys = {
  mr: (project: number, iid: number, lang: string) => ['translations', project, iid, lang] as const,
};

/** A display language the API translates into (`null`: another one). */
export function translationLang(language: string): TranslationLang | null {
  const base = language.split('-')[0];
  return base === 'ja' || base === 'en' || base === 'id' ? base : null;
}

/** Whether a field waits for its translation. */
export function hasPending(data: Translations | undefined): boolean {
  return data !== undefined && data.enabled && data.fields.some((f) => f.state === 'pending');
}

/** Whether the screen says anything about translation: the instance
 * translates and some field is in another language. */
export function translatable(data: Translations | undefined): boolean {
  return (
    data !== undefined &&
    data.enabled &&
    data.fields.some((f) => f.state !== 'same_language' && f.state !== 'skipped')
  );
}

/** The next read's wait after `reads` reads (`false`: nothing pending). */
export function translationPollInterval(data: Translations | undefined, reads: number): number | false {
  if (!hasPending(data)) return false;
  const i = Math.min(Math.max(reads - 1, 0), TRANSLATION_POLL_MS.length - 1);
  return TRANSLATION_POLL_MS[i] ?? 60000;
}

export function useMrTranslations(project: number, iid: number, lang: TranslationLang | null) {
  const api = useApi();
  return useQuery({
    queryKey: translationKeys.mr(project, iid, lang ?? 'none'),
    enabled: lang !== null,
    queryFn: ({ signal }) =>
      call(() =>
        api.GET('/api/v1/projects/{id}/merge-requests/{iid}/translations', {
          signal,
          params: { path: { id: project, iid: String(iid) }, query: { lang: lang ?? 'en' } },
        }),
      ),
    refetchInterval: (q) => translationPollInterval(q.state.data, q.state.dataUpdateCount),
  });
}

/** Ask the worker to translate (once per screen and language). */
export function useRequestTranslations(project: number, iid: number) {
  const api = useApi();
  const client = useQueryClient();
  return useMutation({
    mutationFn: (lang: TranslationLang) =>
      call(() =>
        api.POST('/api/v1/projects/{id}/merge-requests/{iid}/translations/requests', {
          params: { path: { id: project, iid: String(iid) } },
          body: { lang },
        }),
      ),
    onSuccess: (_data, lang) =>
      client.invalidateQueries({ queryKey: translationKeys.mr(project, iid, lang) }),
  });
}
