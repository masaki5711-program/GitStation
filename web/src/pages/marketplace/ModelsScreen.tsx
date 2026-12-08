// /-/marketplace/-/models (plan 16 §10.1 (3), §11.4 P3): the caller's own
// agent models — nobody else's (the API answers only the caller's rows).
// Each model: its newest version, "open in the builder", the ZIP, "apply to
// a project" (the builder bot's MR) and "archive" (confirmed in a dialog:
// an archived model stays readable and takes no new version). Its versions
// open under it. Archived models are listed apart, read-only.
import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';

import {
  splitArchived,
  useArchiveModel,
  useModels,
  useModelVersions,
  versionZip,
  zipName,
  type AgentModel,
} from '../../api/agentModels';
import { useApi } from '../../api/context';
import controls from '../../components/controls.module.css';
import { QueryError } from '../../components/QueryError';
import { SkeletonList } from '../../components/Skeleton';
import { formatDateTime } from '../../features/labels';
import { useDocumentTitle } from '../../hooks/useDocumentTitle';
import { EmptyState } from '../../ui/EmptyState';
import { Modal } from '../../ui/Modal';
import { PageHeader } from '../../ui/PageHeader';
import { Denied } from '../settings/common';
import settings from '../settings/Settings.module.css';
import styles from './Marketplace.module.css';
import { ApplyToProjectForm, ZipButton } from './ModelActions';
import { BUILDER_PATH, MARKETPLACE_PATH, builderUrl } from '../../features/marketplace/paths';

const short = (digest: string) => (digest.startsWith('sha256:') ? digest.slice(7, 19) : digest.slice(0, 12));

export function ModelsScreen() {
  const { t } = useTranslation();
  const models = useModels();
  useDocumentTitle(`${t('models.title')} · ${t('market.title')}`);
  const [applying, setApplying] = useState<{ model: AgentModel; version: number } | null>(null);
  const [archiving, setArchiving] = useState<AgentModel | null>(null);
  const [archived, setArchived] = useState('');
  const status = useRef<HTMLParagraphElement>(null);
  useEffect(() => {
    if (archived !== '') status.current?.focus();
  }, [archived]);
  const split = models.isSuccess ? splitArchived(models.data.models) : null;
  return (
    <div className={styles.page}>
      <Link to={MARKETPLACE_PATH} className={styles.back}>
        {t('market.back')}
      </Link>
      <PageHeader
        title={t('models.title')}
        subtitle={t('models.subtitle')}
        actions={
          <Link to={BUILDER_PATH} className={controls.primary}>
            {t('market.builderOpen')}
          </Link>
        }
      />
      {/* The answer takes the focus (and so is read); not a live region too. */}
      {archived !== '' && (
        <p className={styles.statusLine} ref={status} tabIndex={-1}>
          {archived}
        </p>
      )}
      {models.isPending && <SkeletonList rows={3} />}
      {models.isError && (
        <QueryError
          error={models.error}
          onRetry={() => {
            void models.refetch();
          }}
        />
      )}
      {split !== null && split.active.length === 0 && split.archived.length === 0 && (
        <EmptyState
          icon="folder"
          reason={t('models.empty')}
          hints={[t('models.emptyHint')]}
          live
          action={
            <Link to={BUILDER_PATH} className={controls.primary}>
              {t('market.builderOpen')}
            </Link>
          }
        />
      )}
      {split !== null && split.active.length > 0 && (
        <section className={styles.section} aria-labelledby="models-active">
          <h2 id="models-active" className={styles.sectionTitle}>
            {t('models.active', { n: split.active.length })}
          </h2>
          <ul className={styles.models}>
            {split.active.map((m) => (
              <ModelCard
                key={m.id}
                model={m}
                onApply={(version) => {
                  setApplying({ model: m, version });
                }}
                onArchive={() => {
                  setArchived('');
                  setArchiving(m);
                }}
              />
            ))}
          </ul>
        </section>
      )}
      {split !== null && split.active.length === 0 && split.archived.length > 0 && (
        <p className={styles.next}>{t('models.allArchived')}</p>
      )}
      {split !== null && split.archived.length > 0 && (
        <section className={styles.section} aria-labelledby="models-archived">
          <h2 id="models-archived" className={styles.sectionTitle}>
            {t('models.archived', { n: split.archived.length })}
          </h2>
          <p className={styles.hint}>{t('models.archivedHint')}</p>
          <ul className={styles.models}>
            {split.archived.map((m) => (
              <ModelCard key={m.id} model={m} onApply={null} onArchive={null} />
            ))}
          </ul>
        </section>
      )}
      <Modal
        open={applying !== null}
        title={
          applying === null ? '' : t('models.apply.title', { name: applying.model.name, version: applying.version })
        }
        onClose={() => {
          setApplying(null);
        }}
      >
        {applying !== null && (
          <ApplyToProjectForm modelId={applying.model.id} version={applying.version} initialFocus />
        )}
      </Modal>
      <ArchiveDialog
        model={archiving}
        onClose={() => {
          setArchiving(null);
        }}
        onDone={(name) => {
          setArchiving(null);
          setArchived(t('models.archive.done', { name }));
        }}
      />
    </div>
  );
}

function ModelCard({
  model,
  onApply,
  onArchive,
}: {
  model: AgentModel;
  /** null: no "apply" (an archived model). */
  onApply: ((version: number) => void) | null;
  onArchive: (() => void) | null;
}) {
  const { t, i18n } = useTranslation();
  const api = useApi();
  const [open, setOpen] = useState(false);
  const headingId = `model-${String(model.id)}`;
  const versionsId = `model-${String(model.id)}-versions`;
  const latest = model.latest_version;
  const digest = model.latest_lock_digest;
  return (
    <li className={model.archived_at === null ? styles.model : styles.modelArchived}>
      <h3 id={headingId} className={styles.modelTitle}>
        {model.name}
      </h3>
      <p className={styles.meta}>
        {model.latest_saved_at === null
          ? t('models.metaNoDate', { version: latest })
          : t('models.meta', { version: latest, at: formatDateTime(model.latest_saved_at, i18n.language) })}
        {digest !== null && (
          <>
            {' · '}
            <code>{short(digest)}</code>
          </>
        )}
      </p>
      {model.archived_at !== null && (
        <p className={styles.meta}>{t('models.archivedAt', { at: formatDateTime(model.archived_at, i18n.language) })}</p>
      )}
      <div className={styles.actions}>
        <Link
          to={builderUrl({ model: model.id, version: latest })}
          className={onApply === null ? controls.button : controls.primary}
          aria-label={t('models.openInBuilderOf', { name: model.name })}
        >
          {t('models.openInBuilder')}
        </Link>
        {onApply !== null && (
          <button
            type="button"
            className={controls.button}
            aria-label={t('models.applyOf', { name: model.name })}
            onClick={() => {
              onApply(latest);
            }}
          >
            {t('models.apply.open')}
          </button>
        )}
        {digest !== null && (
          <ZipButton
            label={t('models.zip.label')}
            ariaLabel={t('models.zip.of', { name: model.name })}
            name={zipName(digest)}
            fetchZip={() => versionZip(api, model.id, latest)}
          />
        )}
        <button
          type="button"
          className={controls.button}
          aria-expanded={open}
          aria-controls={versionsId}
          onClick={() => {
            setOpen((o) => !o);
          }}
        >
          {open ? t('models.hideVersions') : t('models.showVersions')}
        </button>
        {onArchive !== null && (
          <button
            type="button"
            className={settings.dangerQuiet}
            aria-label={t('models.archive.of', { name: model.name })}
            onClick={onArchive}
          >
            {t('models.archive.open')}
          </button>
        )}
      </div>
      <div id={versionsId}>{open && <Versions model={model} onApply={onApply} />}</div>
    </li>
  );
}

function Versions({ model, onApply }: { model: AgentModel; onApply: ((version: number) => void) | null }) {
  const { t, i18n } = useTranslation();
  const api = useApi();
  const versions = useModelVersions(model.id);
  if (versions.isPending) return <SkeletonList rows={2} />;
  if (versions.isError) {
    return (
      <QueryError
        error={versions.error}
        onRetry={() => {
          void versions.refetch();
        }}
      />
    );
  }
  const label = t('models.versionsOf', { name: model.name });
  return (
    <div className={settings.scroll} role="region" aria-label={label} tabIndex={0}>
      <table className={settings.table}>
        <caption className={settings.srOnly}>{label}</caption>
        <thead>
          <tr>
            <th scope="col">{t('models.col.version')}</th>
            <th scope="col">{t('models.col.saved')}</th>
            <th scope="col">{t('models.col.digest')}</th>
            <th scope="col">{t('common.actions')}</th>
          </tr>
        </thead>
        <tbody>
          {versions.data.versions.map((v) => (
            <tr key={v.version}>
              <th scope="row">{t('models.versionN', { version: v.version })}</th>
              <td>{formatDateTime(v.created_at, i18n.language)}</td>
              <td>
                <code>{short(v.lock_digest)}</code>
              </td>
              <td>
                <span className={settings.inline}>
                  <Link
                    to={builderUrl({ model: model.id, version: v.version })}
                    aria-label={t('models.openVersionOf', { version: v.version })}
                  >
                    {t('models.openInBuilder')}
                  </Link>
                  <ZipButton
                    label={t('models.zip.label')}
                    ariaLabel={t('models.zip.ofVersion', { version: v.version })}
                    name={zipName(v.lock_digest)}
                    fetchZip={() => versionZip(api, model.id, v.version)}
                  />
                  {onApply !== null && (
                    <button
                      type="button"
                      className={controls.button}
                      aria-label={t('models.applyVersionOf', { version: v.version })}
                      onClick={() => {
                        onApply(v.version);
                      }}
                    >
                      {t('models.apply.open')}
                    </button>
                  )}
                </span>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function ArchiveDialog({
  model,
  onClose,
  onDone,
}: {
  model: AgentModel | null;
  onClose: () => void;
  onDone: (name: string) => void;
}) {
  const { t } = useTranslation();
  const archive = useArchiveModel();
  return (
    <Modal
      open={model !== null}
      busy={archive.isPending}
      title={model === null ? '' : t('models.archive.title', { name: model.name })}
      onClose={() => {
        archive.reset();
        onClose();
      }}
    >
      {model !== null && (
        <div className={styles.dialogForm}>
          <p>{t('models.archive.explain')}</p>
          {archive.isError && <Denied error={archive.error} />}
          <div className={styles.actions}>
            <button
              type="button"
              className={settings.danger}
              aria-disabled={archive.isPending ? 'true' : undefined}
              onClick={() => {
                if (archive.isPending) return;
                archive.mutate(model.id, {
                  onSuccess: () => {
                    archive.reset();
                    onDone(model.name);
                  },
                });
              }}
            >
              {archive.isPending ? t('models.archive.busy') : t('models.archive.confirm')}
            </button>
          </div>
        </div>
      )}
    </Modal>
  );
}
