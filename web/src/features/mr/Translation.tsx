// The machine translation of a merge request's title, description and
// notes (plan 23, ADR-0043). The original renders at once; the translation
// replaces it when ready, always with the 「機械翻訳 (AI)」 mark in words and
// a page-level 原文 / 翻訳 switch. A translation is Markdown like the source
// and is rendered by the same sanitized MarkdownView (never raw HTML); it
// is shown only — its mentions and references notify or close nothing.
import { createContext, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';

import {
  hasPending,
  translatable,
  translationLang,
  useMrTranslations,
  useRequestTranslations,
  type Translations,
} from '../../api/translations';
import styles from './Mr.module.css';

/** What a field shows. */
export interface FieldText {
  text: string;
  /** The text is the machine translation. */
  translated: boolean;
  /** The translation is still being made. */
  pending: boolean;
}

/** The text of `field` (pure): the translation when it is ready and the
 * reader did not ask for the original; the original otherwise. */
export function pickText(
  field: string,
  source: string,
  data: Translations | undefined,
  showOriginal: boolean,
): FieldText {
  const f = data?.enabled ? data.fields.find((x) => x.field === field) : undefined;
  if (f === undefined) return { text: source, translated: false, pending: false };
  if (f.state === 'ready' && typeof f.body === 'string' && !showOriginal) {
    return { text: f.body, translated: true, pending: false };
  }
  return { text: source, translated: false, pending: f.state === 'pending' };
}

interface TranslationValue {
  data: Translations | undefined;
  failed: boolean;
  showOriginal: boolean;
  setShowOriginal: (v: boolean) => void;
}

const Ctx = createContext<TranslationValue | null>(null);

export function MrTranslationProvider({
  projectId,
  iid,
  children,
}: {
  projectId: number;
  iid: number;
  children: ReactNode;
}) {
  const { i18n } = useTranslation();
  const lang = translationLang(i18n.language);
  const query = useMrTranslations(projectId, iid, lang);
  const request = useRequestTranslations(projectId, iid);
  const [showOriginal, setShowOriginal] = useState(false);
  const asked = useRef<string | null>(null);
  const pending = hasPending(query.data);
  useEffect(() => {
    // Ask once per screen and language while something is pending.
    if (lang === null || !pending || asked.current === lang) return;
    asked.current = lang;
    request.mutate(lang);
  }, [lang, pending, request]);
  const value = useMemo(
    () => ({ data: query.data, failed: query.isError, showOriginal, setShowOriginal }),
    [query.data, query.isError, showOriginal],
  );
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}

/** The text of a field on this screen (the original without a provider). */
export function useFieldText(field: string, source: string): FieldText {
  const v = useContext(Ctx);
  return pickText(field, source, v?.data, v?.showOriginal ?? false);
}

/** 「機械翻訳 (AI)」 beside a translated field (words, never colour alone). */
export function TranslatedMark({ text }: { text: FieldText }) {
  const { t } = useTranslation();
  if (!text.translated) return null;
  return (
    <span className={styles.translatedMark} data-testid="translated-mark">
      {t('translation.mark')}
    </span>
  );
}

/** The page-level line: what is shown and the 原文 / 翻訳 switch. */
export function TranslationBar() {
  const { t } = useTranslation();
  const v = useContext(Ctx);
  if (v === null) return null;
  if (v.failed) {
    return (
      <p className={styles.translationBar} role="status" data-testid="translation-bar">
        {t('translation.failed')}
      </p>
    );
  }
  if (!translatable(v.data)) return null;
  const ready = v.data?.fields.some((f) => f.state === 'ready') ?? false;
  const pending = hasPending(v.data);
  return (
    <p className={styles.translationBar} role="status" data-testid="translation-bar">
      <span>
        {v.showOriginal || !ready
          ? pending
            ? t('translation.pending')
            : t('translation.original')
          : t('translation.showing')}
      </span>{' '}
      {ready && (
        <button
          type="button"
          className={styles.translationToggle}
          aria-pressed={v.showOriginal}
          onClick={() => {
            v.setShowOriginal(!v.showOriginal);
          }}
        >
          {v.showOriginal ? t('translation.showTranslation') : t('translation.showOriginal')}
        </button>
      )}
    </p>
  );
}
