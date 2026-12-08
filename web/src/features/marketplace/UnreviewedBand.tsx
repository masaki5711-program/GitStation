// The "unreviewed parts" band (plan 16 §10.1-4, §11.5 P4): a lock that pins a
// community (unreviewed) part is never merged automatically — a person
// approves it. Shown on a merge request (its source branch's lock) and on the
// project's agent settings (the default branch's lock). While the instance
// forbids community parts, the band also says forge/agent-lock fails.
import { useId } from 'react';
import { useTranslation } from 'react-i18next';

import styles from './Marks.module.css';

export function UnreviewedBand({ parts, forbidden }: { parts: readonly string[]; forbidden: boolean }) {
  const { t } = useTranslation();
  const id = useId();
  if (parts.length === 0) return null;
  return (
    <section className={styles.unreviewedBand} aria-labelledby={id} data-testid="unreviewed-band">
      <h2 id={id} className={styles.unreviewedTitle}>
        {t('market.unreviewedBand.title')}
      </h2>
      <p className={styles.unreviewedText}>{t('market.unreviewedBand.why', { n: parts.length })}</p>
      <ul className={styles.unreviewedList} aria-label={t('market.unreviewedBand.listLabel')}>
        {parts.map((p) => (
          <li key={p}>
            <code>{p}</code>
          </li>
        ))}
      </ul>
      {forbidden && <p className={styles.unreviewedText}>{t('market.unreviewedBand.forbidden')}</p>}
    </section>
  );
}
