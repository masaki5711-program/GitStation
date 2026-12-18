// The machine translation of a wiki page or a document (plan 23 phase 2,
// ADR-0043 Amendment 2026-12-18). The original renders at once; the
// translation replaces it when ready — always with the 「機械翻訳 (AI)」 mark in
// words and a 原文 / 翻訳 switch. Only the default branch's tip is translated:
// an answer about another commit than the one shown is ignored (the original
// stays). A person's translation (`<id>.<lang>.md`) wins: then nothing is
// shown here. A translation is Markdown like the source and goes through the
// same sanitized MarkdownView (never raw HTML); it is shown only.
import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';

import {
  sourcePending,
  translationLang,
  useRequestSourceTranslations,
  useSourceTranslations,
  type SourceTarget,
  type SourceTranslationField,
  type SourceTranslations,
} from '../api/translations';
import styles from './SourceTranslation.module.css';

export interface SourceTranslation {
  /** The answer when it is about the commit shown (else `undefined`). */
  data: SourceTranslations | undefined;
  failed: boolean;
  showOriginal: boolean;
  setShowOriginal: (v: boolean) => void;
}

/** The answer when it is about `commit` (pure). */
export function forCommit(
  data: SourceTranslations | undefined,
  commit: string | null,
): SourceTranslations | undefined {
  return data !== undefined && data.commit !== null && data.commit === commit ? data : undefined;
}

/** The translation of a wiki page or document shown at `commit` (`target`
 * `null`: none — another revision, or a person's translation is shown). */
export function useSourceTranslation(target: SourceTarget | null, commit: string | null): SourceTranslation {
  const { i18n } = useTranslation();
  const lang = translationLang(i18n.language);
  const query = useSourceTranslations(target, lang);
  const request = useRequestSourceTranslations(target);
  const [showOriginal, setShowOriginal] = useState(false);
  const asked = useRef<string | null>(null);
  const data = forCommit(query.data, commit);
  const pending = sourcePending(data);
  useEffect(() => {
    // Ask once per screen and language while something is pending.
    if (lang === null || !pending || asked.current === lang) return;
    asked.current = lang;
    request.mutate(lang);
  }, [lang, pending, request]);
  return { data, failed: query.isError, showOriginal, setShowOriginal };
}

/** The translated Markdown of `field` when it is to be shown (pure). */
export function shownBody(
  tr: Pick<SourceTranslation, 'data' | 'showOriginal'>,
  field: SourceTranslationField | undefined,
): string | null {
  if (tr.showOriginal || field === undefined || tr.data?.enabled !== true || tr.data.human) return null;
  return field.state === 'ready' && typeof field.body === 'string' ? field.body : null;
}

/** The document's sections paired with their fields by heading, in order
 * (pure): a section without its field shows the original. */
export function matchSections(
  sections: readonly { heading: string | null }[],
  fields: SourceTranslationField[],
): (SourceTranslationField | undefined)[] {
  let next = 0;
  return sections.map((s) => {
    const k = fields.findIndex((f, i) => i >= next && (f.heading ?? null) === s.heading);
    if (k < 0) return undefined;
    next = k + 1;
    return fields[k];
  });
}

/** A translated section's own `## heading` line and the rest (pure). */
export function splitHeading(body: string): { heading: string | null; rest: string } {
  const m = /^ {0,3}##[ \t]+([^\n]*?)(?:[ \t]+#+)?[ \t]*(?:\n|$)/.exec(body);
  if (m === null) return { heading: null, rest: body };
  return { heading: m[1] ?? '', rest: body.slice(m[0].length) };
}

/** 「機械翻訳 (AI)」 beside a translated part (words, never colour alone). */
export function TranslatedMark() {
  const { t } = useTranslation();
  return (
    <span className={styles.mark} data-testid="translated-mark">
      {t('translation.mark')}
    </span>
  );
}

/** The line: what is shown, the 原文 / 翻訳 switch, and (`note`) that the
 * numbers were checked but the original decides. */
export function SourceTranslationBar({ tr, note }: { tr: SourceTranslation; note: boolean }) {
  const { t } = useTranslation();
  if (tr.failed) {
    return (
      <p className={styles.bar} role="status" data-testid="source-translation-bar">
        {t('translation.failed')}
      </p>
    );
  }
  const d = tr.data;
  if (d === undefined || !d.enabled || d.human) return null;
  if (d.fields.some((f) => f.state === 'too_large')) {
    return (
      <p className={styles.bar} role="status" data-testid="source-translation-bar">
        {t('translation.tooLarge')}
      </p>
    );
  }
  if (!d.fields.some((f) => f.state !== 'same_language' && f.state !== 'skipped')) return null;
  const ready = d.fields.some((f) => f.state === 'ready');
  const showing = ready && !tr.showOriginal;
  return (
    <div className={styles.bar} role="status" data-testid="source-translation-bar">
      <p className={styles.line}>
        <span>
          {showing
            ? t('translation.showing')
            : sourcePending(d)
              ? t('translation.pending')
              : t('translation.original')}
        </span>
        {ready && (
          <button
            type="button"
            className={styles.toggle}
            aria-pressed={tr.showOriginal}
            onClick={() => {
              tr.setShowOriginal(!tr.showOriginal);
            }}
          >
            {tr.showOriginal ? t('translation.showTranslation') : t('translation.showOriginal')}
          </button>
        )}
      </p>
      {showing && note && (
        <p className={styles.note} data-testid="spec-translation-note">
          {t('translation.specNote')}
        </p>
      )}
    </div>
  );
}
