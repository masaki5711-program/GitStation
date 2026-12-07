// `/{group}/-/settings` and `/{group}/-/members`: the group's name and
// description, its visibility (plan 15: the narrowest on the chain applies;
// narrowing asks first with the number of projects it hides), move / rename,
// and its members. (A group cannot be deleted through the API yet.)
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';

import { call } from '../../api/client';
import { useApi } from '../../api/context';
import type { Group, Visibility } from '../../api/types';
import { RadioField } from '../../components/Field';
import controls from '../../components/controls.module.css';
import { Breadcrumb } from '../../components/Breadcrumb';
import { Loading } from '../../components/Loading';
import { MovedNotice } from '../../components/MovedNotice';
import { QueryError } from '../../components/QueryError';
import { encodePath } from '../../features/repoUrls';
import { useDocumentTitle } from '../../hooks/useDocumentTitle';
import { ConfirmDialog, Denied, Section, useConfirm, useRefreshSessionOn403 } from './common';
import { GeneralForm, MoveForm } from './Forms';
import { MembersScreen } from './Members';
import styles from './Settings.module.css';
import { PageHeader } from '../../ui/PageHeader';

export function GroupViews({ groupId, word }: { groupId: number; word: 'settings' | 'members' }) {
  const { t } = useTranslation();
  const api = useApi();
  const queryClient = useQueryClient();
  const group = useQuery({
    queryKey: ['group', groupId],
    queryFn: ({ signal }) =>
      call(() => api.GET('/api/v1/groups/{id}', { signal, params: { path: { id: groupId } } })),
  });
  useDocumentTitle(word === 'settings' ? t('settings.title') : t('members.title'));
  if (group.isPending) return <Loading />;
  if (group.isError) {
    return (
      <QueryError
        error={group.error}
        onRetry={() => {
          void group.refetch();
        }}
      />
    );
  }
  const g = group.data;
  const base = `/${encodePath(g.path)}`;
  return (
    <>
      <Breadcrumb path={g.path} />
      <MovedNotice />
      <nav aria-label={t('repo.navLabel')} className={styles.tabs}>
        <Link to={base} className={styles.tab}>
          {g.display_name}
        </Link>
        <Link
          to={`${base}/-/settings`}
          className={styles.tab}
          {...(word === 'settings' ? { 'aria-current': 'page' as const } : {})}
        >
          {t('settings.title')}
        </Link>
        <Link
          to={`${base}/-/members`}
          className={styles.tab}
          {...(word === 'members' ? { 'aria-current': 'page' as const } : {})}
        >
          {t('members.title')}
        </Link>
      </nav>
      {word === 'members' ? (
        <MembersScreen scope={{ kind: 'group', id: groupId }} />
      ) : (
        <>
          <PageHeader title={t('settings.title')} />
          <Section id="general-title" title={t('settings.general')}>
            <GeneralForm
              displayName={g.display_name}
              description={g.description}
              save={async (body) => {
                const next = await call(() =>
                  api.PATCH('/api/v1/groups/{id}', { params: { path: { id: groupId } }, body }),
                );
                queryClient.setQueryData(['group', groupId], next);
                void queryClient.invalidateQueries({ queryKey: ['groups'] });
                return next;
              }}
            />
          </Section>
          <Section id="group-visibility-title" title={t('settings.groupVisibility.title')}>
            <GroupVisibilityForm
              key={g.visibility}
              group={g}
              onSaved={(next) => {
                queryClient.setQueryData(['group', groupId], next);
                // What applies below changes too (the narrowest on the chain).
                void queryClient.invalidateQueries({ queryKey: ['groups'] });
                void queryClient.invalidateQueries({ queryKey: ['projects'] });
              }}
            />
          </Section>
          <Section id="move-title" title={t('settings.move.title')}>
            <MoveForm kind="group" id={groupId} path={g.path} />
          </Section>
        </>
      )}
    </>
  );
}

/** The group's own visibility. Widening is saved at once (the server refuses
 * one wider than a parent); narrowing first asks the server how many projects
 * below it become private (`preview`) and confirms. */
function GroupVisibilityForm({ group, onSaved }: { group: Group; onSaved: (g: Group) => void }) {
  const { t } = useTranslation();
  const api = useApi();
  const refresh = useRefreshSessionOn403();
  const current: Visibility = group.visibility === 'internal' ? 'internal' : 'private';
  const [value, setValue] = useState<Visibility>(current);
  const confirm = useConfirm<number>();
  const change = useMutation({
    mutationFn: (body: { visibility: Visibility; preview?: boolean }) =>
      call(() =>
        api.PATCH('/api/v1/groups/{id}/visibility', {
          params: { path: { id: group.id } },
          body,
        }),
      ),
    onError: refresh,
  });
  const save = (visibility: Visibility) => {
    change.mutate(
      { visibility },
      {
        onSuccess: (r) => {
          confirm.close();
          onSaved(r.group);
        },
      },
    );
  };
  const narrowing = current === 'internal' && value === 'private';
  return (
    <form
      className={styles.narrow}
      onSubmit={(e) => {
        e.preventDefault();
        if (change.isPending || value === current) return;
        if (!narrowing) {
          save(value);
          return;
        }
        change.mutate(
          { visibility: value, preview: true },
          {
            onSuccess: (r) => {
              change.reset();
              confirm.ask(r.affected_projects);
            },
          },
        );
      }}
    >
      {group.effective_visibility === 'private' && current === 'internal' && (
        <p className={styles.muted}>{t('settings.groupVisibility.inherited')}</p>
      )}
      <RadioField<Visibility>
        legend={t('form.visibility')}
        name="group-visibility"
        value={value}
        onChange={(v) => {
          change.reset();
          setValue(v);
        }}
        choices={[
          { value: 'private', label: t('visibility.private'), help: t('settings.groupVisibility.privateHelp') },
          { value: 'internal', label: t('visibility.internal'), help: t('settings.groupVisibility.internalHelp') },
        ]}
      />
      {change.isError && confirm.target === null && <Denied error={change.error} />}
      <button
        type="submit"
        className={controls.primary}
        aria-disabled={change.isPending ? 'true' : undefined}
      >
        {change.isPending ? t('settings.saving') : t('settings.groupVisibility.save')}
      </button>
      <span role="status" className={styles.muted}>
        {change.isSuccess && change.data.changed ? t('settings.saved') : ''}
      </span>
      <ConfirmDialog
        open={confirm.target !== null}
        title={t('settings.groupVisibility.confirmTitle')}
        message={t('settings.groupVisibility.confirmMessage', { count: confirm.target ?? 0 })}
        confirmLabel={t('settings.groupVisibility.confirm')}
        busy={change.isPending}
        error={change.isError ? change.error : null}
        onConfirm={() => {
          save('private');
        }}
        onCancel={() => {
          change.reset();
          confirm.close();
        }}
      />
    </form>
  );
}
