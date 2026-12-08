// What the builder, "My models" and the project's agent settings share
// (plan 16 §11.4 P3): downloading a ZIP, applying a saved version to a
// project (the builder bot's merge request) and the line that says what
// came of it. Failures show the server's user_message and request id
// (QueryError); results are announced (role="status").
import { useState, type SyntheticEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';

import { useApplyToPath, type BuildCompiled } from '../../api/agentModels';
import { TextField } from '../../components/Field';
import controls from '../../components/controls.module.css';
import { ErrorSummary } from '../../features/CreateDialogs';
import { saveBlob } from '../../features/download';
import { pullUrl } from '../../features/repoUrls';
import { Denied } from '../settings/common';
import styles from './Marketplace.module.css';

/** A button that fetches a ZIP and hands it to the browser. */
export function ZipButton({
  label,
  name,
  fetchZip,
  primary = false,
  ariaLabel,
}: {
  label: string;
  /** The accessible name when the visible label alone is ambiguous (it must
   * contain the visible label, WCAG 2.5.3). */
  ariaLabel?: string;
  /** The file name the download gets. */
  name: string;
  fetchZip: () => Promise<Blob>;
  primary?: boolean;
}) {
  const { t } = useTranslation();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>(null);
  const [done, setDone] = useState('');
  const click = () => {
    if (busy) return;
    setBusy(true);
    setError(null);
    setDone('');
    fetchZip()
      .then((blob) => {
        saveBlob(blob, name);
        setDone(t('models.zip.done', { name }));
      })
      .catch((e: unknown) => {
        setError(e);
      })
      .finally(() => {
        setBusy(false);
      });
  };
  return (
    <div>
      <div className={styles.zip}>
        <button
          type="button"
          className={primary ? controls.primary : controls.button}
          aria-disabled={busy ? 'true' : undefined}
          aria-label={busy || ariaLabel === undefined ? undefined : ariaLabel}
          onClick={click}
        >
          {busy ? t('models.zip.busy') : label}
        </button>
        <span role="status" className={styles.statusLine}>
          {done}
        </span>
      </div>
      {error !== null && <Denied error={error} />}
    </div>
  );
}

/** What applying did: the merge request (or the commit without one). */
export function AppliedLine({ project, compiled }: { project: string; compiled: BuildCompiled }) {
  const { t } = useTranslation();
  const mr = compiled.merge_request ?? null;
  if (mr !== null) {
    return (
      <p>
        {t('models.apply.done', { iid: mr.iid, project })}{' '}
        <Link to={pullUrl(project, mr.iid)}>{t('agentBuilder.openMr', { iid: mr.iid })}</Link>
      </p>
    );
  }
  return (
    <p>
      {t('agentBuilder.committedOnly', { branch: compiled.branch })} {compiled.merge_request_error?.message}
    </p>
  );
}

const PROJECT_PATH = /^[^/\s]+(?:\/[^/\s]+)+$/;

/** Apply a saved version to the project at a path the person types. */
export function ApplyToProjectForm({
  modelId,
  version,
  initialFocus = false,
}: {
  modelId: number;
  version: number;
  initialFocus?: boolean;
}) {
  const { t } = useTranslation();
  const apply = useApplyToPath();
  const [path, setPath] = useState('');
  const [attempt, setAttempt] = useState(0);
  const p = path.trim().replace(/^\/+|\/+$/g, '');
  const error = p === '' ? t('models.apply.projectEmpty') : PROJECT_PATH.test(p) ? null : t('models.apply.projectInvalid');
  const submit = (e: SyntheticEvent) => {
    e.preventDefault();
    if (apply.isPending) return;
    setAttempt((n) => n + 1);
    if (error !== null) return;
    apply.mutate({ id: modelId, version, path: p });
  };
  const result = apply.data;
  return (
    <form onSubmit={submit} noValidate className={styles.dialogForm}>
      <p className={styles.hint}>{t('models.apply.explain', { version })}</p>
      <ErrorSummary errors={error === null ? [] : [error]} attempt={attempt} />
      <TextField
        label={t('models.apply.project')}
        value={path}
        onChange={(v) => {
          setPath(v);
          if (apply.data !== undefined || apply.isError) apply.reset();
        }}
        error={attempt > 0 ? error : null}
        help={t('models.apply.projectHelp')}
        required
        initialFocus={initialFocus}
      />
      <div className={styles.actions}>
        <button type="submit" className={controls.primary} aria-disabled={apply.isPending ? 'true' : undefined}>
          {apply.isPending ? t('models.apply.busy') : t('models.apply.submit')}
        </button>
      </div>
      {apply.isError && <Denied error={apply.error} />}
      <div role="status" className={styles.result}>
        {result?.kind === 'not_project' && <p className={styles.warning}>{t('models.apply.notProject', { path: p })}</p>}
        {result?.kind === 'applied' && <AppliedLine project={result.projectPath} compiled={result.compiled} />}
      </div>
    </form>
  );
}
