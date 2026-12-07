// The gstn CLI distribution: first the one-line installer for each shipped
// target (ADR-0042: a script served at /-/gstn/install.{ps1,sh} that
// downloads, checks the SHA-256, adds gstn to PATH and runs `gstn setup`),
// then, as the secondary path, the binaries themselves (only the targets
// actually present) with their size and SHA-256 and the manual steps. Since
// the ADR-0042 amendment of 2026-12-07 no token is involved: the download
// is public (a plain same-origin link, answered with Content-Disposition)
// and `gstn setup` (the browser approval) is the only sign-in step. Shown on
// the access-token page and, without a session too, at /-/cli.
import { useQuery } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';

import { call } from '../../api/client';
import { useApi } from '../../api/context';
import type { components } from '../../api/schema.gen';
import { CopyButton } from '../../components/CopyButton';
import { Loading } from '../../components/Loading';
import { QueryError } from '../../components/QueryError';
import { formatBytes } from '../../features/labels';
import { installCommand, installLabel } from './cliInstall';
import { Section } from './common';
import styles from './Settings.module.css';

type Client = components['schemas']['ClientItem'];

// Commands, not prose: the same in every language.
const SETUP_COMMANDS = ['gstn --version', 'gstn setup', 'gstn auth status'].join('\n');

function targetLabel(t: (key: string) => string, target: string): string {
  if (target === 'windows-x86_64') return t('cli.windows');
  if (target === 'linux-x86_64') return t('cli.linux');
  return target;
}

export function CliDownloads() {
  const { t } = useTranslation();
  const api = useApi();
  const clients = useQuery({
    queryKey: ['clients'],
    queryFn: ({ signal }) => call(() => api.GET('/api/v1/clients', { signal })),
  });
  return (
    <Section id="cli-title" title={t('cli.title')}>
      <p className={styles.hint}>
        {t('cli.explain')} <a href="#cli-setup">{t('cli.setupLink')}</a>
      </p>
      {clients.isPending && <Loading />}
      {clients.isError && (
        <QueryError
          error={clients.error}
          onRetry={() => {
            void clients.refetch();
          }}
        />
      )}
      {clients.isSuccess &&
        (clients.data.items.length === 0 ? (
          <p className={styles.hint}>{t('cli.none')}</p>
        ) : (
          <>
            <Installers clients={clients.data.items} />
            <h3 className={styles.subTitle}>{t('cli.directTitle')}</h3>
            <p className={styles.hint}>{t('cli.directExplain')}</p>
            <ClientTable clients={clients.data.items} />
          </>
        ))}
      <h3 id="cli-setup" className={styles.subTitle} tabIndex={-1}>
        {t('cli.setupTitle')}
      </h3>
      <ol className={styles.steps}>
        <li>{t('cli.stepPlace')}</li>
        <li>{t('cli.stepVerify')}</li>
        <li>{t('cli.stepSetup')}</li>
        <li>{t('cli.stepStatus')}</li>
      </ol>
      <pre className={styles.pre}>
        <code>{SETUP_COMMANDS}</code>
      </pre>
      <p className={styles.hint}>{t('cli.tokenNote')}</p>
    </Section>
  );
}

function Installers({ clients }: { clients: Client[] }) {
  const { t } = useTranslation();
  const origin = window.location.origin;
  const rows = clients.flatMap((c) => {
    const command = installCommand(c.target, origin);
    const label = installLabel(c.target, t);
    return command === null || label === null ? [] : [{ target: c.target, command, label }];
  });
  if (rows.length === 0) return null;
  return (
    <>
      <h3 className={styles.subTitle}>{t('cli.installTitle')}</h3>
      <p className={styles.hint}>{t('cli.installExplain')}</p>
      {rows.map(({ target, command, label }) => {
        const labelId = `cli-install-label-${target}`;
        return (
          <div key={target} className={styles.installer} role="group" aria-labelledby={labelId}>
            <p id={labelId} className={styles.installerLabel}>
              {label}
            </p>
            <pre className={styles.pre}>
              <code data-testid={`cli-install-${target}`}>{command}</code>
            </pre>
            <CopyButton text={command} label={t('cli.copyCommand', { target: label })} />
          </div>
        );
      })}
      <div className={styles.warning} role="note">
        <p>{t('cli.smartScreen')}</p>
      </div>
    </>
  );
}

function ClientTable({ clients }: { clients: Client[] }) {
  const { t, i18n } = useTranslation();
  return (
    <div className={styles.scroll}>
      <table className={styles.table}>
        <thead>
          <tr>
            <th scope="col">{t('cli.target')}</th>
            <th scope="col">{t('cli.version')}</th>
            <th scope="col">{t('cli.size')}</th>
            <th scope="col">{t('cli.sha256')}</th>
            <th scope="col">{t('common.actions')}</th>
          </tr>
        </thead>
        <tbody>
          {clients.map((c) => {
            const label = targetLabel(t, c.target);
            return (
              <tr key={c.target}>
                <th scope="row">{label}</th>
                <td>{c.version}</td>
                <td>{formatBytes(c.size, i18n.language)}</td>
                <td>
                  <code className={styles.hash}>{c.sha256}</code>
                </td>
                <td>
                  <a href={c.download_path} download data-testid={`cli-download-${c.target}`}>
                    {t('cli.download', { target: label })}
                  </a>
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}
