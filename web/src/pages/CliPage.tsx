// The gstn download page (/-/cli): the same section as on the access-token
// page, reachable without a session (ADR-0042 amendment 2026-12-07: the
// binary is public and `gstn setup` is the sign-in), linked from the
// sign-in screen.
import { useTranslation } from 'react-i18next';

import { useDocumentTitle } from '../hooks/useDocumentTitle';
import { CliDownloads } from './settings/CliDownloads';
import styles from './CliPage.module.css';

export function CliPage() {
  const { t } = useTranslation();
  useDocumentTitle(t('cli.pageTitle'));
  return (
    <div className={styles.page}>
      <h1 className={styles.title}>{t('cli.pageTitle')}</h1>
      <p className={styles.lead}>{t('cli.pageLead')}</p>
      <CliDownloads />
    </div>
  );
}
