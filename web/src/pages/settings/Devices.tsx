// 「接続している PC」 (plan 24 P3, ADR-0044 §6): the PCs `gstn setup`
// connected, when each was connected and last used, and 「この PC の接続を外す」
// (both of its tokens stop at once). A disconnected PC stays listed, quiet,
// with the time it was disconnected.
import { useTranslation } from 'react-i18next';

import { useDevices, useRevokeDevice, type Device } from '../../api/devices';
import { Loading } from '../../components/Loading';
import { QueryError } from '../../components/QueryError';
import controls from '../../components/controls.module.css';
import { formatDateTime } from '../../features/labels';
import { ConfirmDialog, Section, useConfirm, useFocusHeading, useRefreshSessionOn403 } from './common';
import styles from './Settings.module.css';

/** What connects a PC (run on the PC; a command, not prose). */
const SETUP_COMMAND = 'gstn setup';

export function Devices() {
  const { t } = useTranslation();
  const devices = useDevices();
  return (
    <Section id="devices-title" title={t('devices.title')}>
      <p className={styles.hint}>{t('devices.explain')}</p>
      {devices.isPending && <Loading />}
      {devices.isError && (
        <QueryError
          error={devices.error}
          onRetry={() => {
            void devices.refetch();
          }}
        />
      )}
      {devices.isSuccess && <DeviceTable devices={devices.data.items} />}
    </Section>
  );
}

function DeviceTable({ devices }: { devices: Device[] }) {
  const { t, i18n } = useTranslation();
  const focusHeading = useFocusHeading();
  const refresh = useRefreshSessionOn403();
  const confirm = useConfirm<Device>();
  const revoke = useRevokeDevice();
  const target = confirm.target;
  if (devices.length === 0) {
    return (
      <>
        <p>{t('devices.none')}</p>
        <p className={styles.hint}>
          {t('devices.howTo')} <code>{SETUP_COMMAND}</code>
        </p>
      </>
    );
  }
  return (
    <>
      <div className={styles.scroll} role="region" aria-label={t('devices.title')} tabIndex={0}>
        <table className={styles.table}>
          <thead>
            <tr>
              <th scope="col">{t('devices.name')}</th>
              <th scope="col">{t('devices.connected')}</th>
              <th scope="col">{t('devices.lastUsed')}</th>
              <th scope="col">{t('common.actions')}</th>
            </tr>
          </thead>
          <tbody>
            {devices.map((d) => (
              <tr key={d.id} className={d.revoked_at === null ? undefined : styles.rowMuted}>
                <th scope="row">{d.name}</th>
                <td>{formatDateTime(d.created_at, i18n.language)}</td>
                <td>
                  {d.last_seen_at === null ? t('devices.never') : formatDateTime(d.last_seen_at, i18n.language)}
                </td>
                <td>
                  {d.revoked_at === null ? (
                    <button
                      type="button"
                      className={styles.dangerQuiet}
                      aria-label={t('devices.revokeOf', { name: d.name })}
                      onClick={() => {
                        revoke.reset();
                        confirm.ask(d);
                      }}
                    >
                      {t('devices.revoke')}
                    </button>
                  ) : (
                    <span className={controls.badge}>
                      {t('devices.revokedOn', { date: formatDateTime(d.revoked_at, i18n.language) })}
                    </span>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {target !== null && (
        <ConfirmDialog
          open
          title={t('devices.revokeTitle')}
          message={<p>{t('devices.revokeBody', { name: target.name })}</p>}
          confirmLabel={t('devices.revoke')}
          busy={revoke.isPending}
          error={revoke.isError ? revoke.error : null}
          onConfirm={() => {
            revoke.mutate(target.id, {
              onSuccess: () => {
                confirm.close();
                focusHeading('devices-title');
              },
              onError: refresh,
            });
          }}
          onCancel={confirm.close}
        />
      )}
    </>
  );
}
