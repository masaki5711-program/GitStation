// Administration (plan 16 §10.1-4, §11.5 P4): the instance's switch that
// forbids community (unreviewed) agent parts. The current state, who changed
// it last, and one button; the confirmation says what changes (how many
// community versions are published, what is refused, that locks holding one
// turn forge/agent-lock red). The server decides again: an administrator's
// web session only (FG-AGENT-0026 is what everyone else then meets).
import { useState } from 'react';
import { useTranslation } from 'react-i18next';

import { useCommunityPolicy, useSetCommunityPolicy } from '../../api/agentPolicy';
import controls from '../../components/controls.module.css';
import { Loading } from '../../components/Loading';
import { QueryError } from '../../components/QueryError';
import { formatDateTime } from '../../features/labels';
import { ConfirmDialog, Section, useFocusHeading, useRefreshSessionOn403 } from './common';
import styles from './Settings.module.css';

export function CommunityPolicy() {
  const { t, i18n } = useTranslation();
  const focusHeading = useFocusHeading();
  const refresh = useRefreshSessionOn403();
  const policy = useCommunityPolicy();
  const set = useSetCommunityPolicy();
  const [asking, setAsking] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const p = policy.data;
  const next = p === undefined ? true : !p.forbidden;
  return (
    <Section id="community-policy-title" title={t('admin.community.title')}>
      <p className={styles.hint}>{t('admin.community.explain')}</p>
      {policy.isPending && <Loading />}
      {policy.isError && (
        <QueryError
          error={policy.error}
          onRetry={() => {
            void policy.refetch();
          }}
        />
      )}
      {p !== undefined && (
        <>
          <p data-testid="community-policy-state">
            <strong>{p.forbidden ? t('admin.community.nowForbidden') : t('admin.community.nowAllowed')}</strong>{' '}
            {p.changed === null
              ? t('admin.community.neverChanged')
              : t('admin.community.changed', {
                  at: p.changed.at === null ? '' : formatDateTime(p.changed.at, i18n.language),
                })}
          </p>
          <p className={styles.muted}>{t('admin.community.published', { n: p.published_community_versions })}</p>
          <p>
            <button
              type="button"
              className={p.forbidden ? controls.button : styles.danger}
              onClick={() => {
                set.reset();
                setNotice(null);
                setAsking(true);
              }}
            >
              {p.forbidden ? t('admin.community.allow') : t('admin.community.forbid')}
            </button>
          </p>
        </>
      )}
      <p role="status" className={styles.muted}>
        {notice ?? ''}
      </p>
      <ConfirmDialog
        open={asking}
        title={next ? t('admin.community.forbidTitle') : t('admin.community.allowTitle')}
        message={
          <>
            <p>
              {next
                ? t('admin.community.forbidImpact', { n: p?.published_community_versions ?? 0 })
                : t('admin.community.allowImpact')}
            </p>
            {next && <p>{t('admin.community.forbidLocks')}</p>}
          </>
        }
        confirmLabel={next ? t('admin.community.forbid') : t('admin.community.allow')}
        busy={set.isPending}
        error={set.isError ? set.error : null}
        onConfirm={() => {
          set.mutate(next, {
            onSuccess: (r) => {
              setAsking(false);
              setNotice(r.forbidden ? t('admin.community.forbiddenDone') : t('admin.community.allowedDone'));
              focusHeading('community-policy-title');
            },
            onError: refresh,
          });
        }}
        onCancel={() => {
          setAsking(false);
        }}
      />
    </Section>
  );
}
