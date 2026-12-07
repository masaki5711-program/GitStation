// The community publish dialog (plan 16 §10.1 B4): a person publishes their
// own part `@<username>/<name>` alone from the tag `<name>/v<version>` of a
// project they maintain. Markdown only (skill, agent, command, rule, base;
// no capability) — the server checks it again and refuses anything else
// with FG-AGENT-0018. The version is unreviewed: it is never auto-merged.
// The address may pre-fill the project and the version (`gstn part publish
// --community … --project … --version …`, ADR-0032 Amendment 2026-12-07);
// publishing still needs a person's click here.
// A refusal shows the server's user_message and request id.
import { useEffect, useRef, useState, type SyntheticEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';

import { COMMUNITY_NAME, hasCommunityNamespace, useCommunityPublish, type PartVersionDetail } from '../../api/marketplace';
import { TextField } from '../../components/Field';
import controls from '../../components/controls.module.css';
import { ErrorSummary } from '../../features/CreateDialogs';
import { Modal } from '../../ui/Modal';
import { Denied } from '../settings/common';
import styles from './Marketplace.module.css';

const VERSION = /^\d+\.\d+\.\d+$/;
const PROJECT = /^[a-z0-9][a-z0-9._-]*(\/[a-z0-9][a-z0-9._-]*)+$/i;

export function CommunityPublishDialog({
  open,
  username,
  initialName,
  initialProject = '',
  initialVersion = '',
  onClose,
}: {
  open: boolean;
  username: string;
  initialName: string;
  initialProject?: string;
  initialVersion?: string;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const publish = useCommunityPublish();
  return (
    <Modal
      open={open}
      busy={publish.isPending}
      title={t('market.community.title')}
      onClose={() => {
        publish.reset();
        onClose();
      }}
    >
      {hasCommunityNamespace(username) ? (
        <CommunityForm
          username={username}
          initial={{ name: initialName, project: initialProject, version: initialVersion }}
          publish={publish}
        />
      ) : (
        <p className={styles.warning}>{t('market.community.noNamespace', { user: username })}</p>
      )}
    </Modal>
  );
}

function CommunityForm({
  username,
  initial,
  publish,
}: {
  username: string;
  initial: { name: string; project: string; version: string };
  publish: ReturnType<typeof useCommunityPublish>;
}) {
  const { t } = useTranslation();
  const [project, setProject] = useState(initial.project);
  const [name, setName] = useState(initial.name);
  const [version, setVersion] = useState(initial.version);
  const [attempt, setAttempt] = useState(0);
  const p = project.trim().replace(/^\/+|\/+$/g, '');
  const n = name.trim();
  const v = version.trim();
  const projectError =
    p === '' ? t('market.community.projectEmpty') : PROJECT.test(p) ? null : t('market.community.projectInvalid');
  const nameError = n === '' ? t('market.community.nameEmpty') : COMMUNITY_NAME.test(n) ? null : t('market.community.nameInvalid');
  const versionError =
    v === '' ? t('market.publish.versionEmpty') : VERSION.test(v) ? null : t('market.publish.versionInvalid');
  const errors = [projectError, nameError, versionError].filter((e): e is string => e !== null);
  const submit = (e: SyntheticEvent) => {
    e.preventDefault();
    if (publish.isPending) return;
    setAttempt((x) => x + 1);
    if (errors.length > 0) return;
    publish.mutate({ user: username, name: n, project: p, tag: `${n}/v${v}` });
  };
  if (publish.isSuccess) return <Published result={publish.data} />;
  return (
    <form onSubmit={submit} noValidate className={styles.dialogForm}>
      <p className={styles.hint}>{t('market.community.explain')}</p>
      <ErrorSummary errors={errors} attempt={attempt} />
      <TextField
        label={t('market.community.project')}
        value={project}
        onChange={setProject}
        error={attempt > 0 ? projectError : null}
        help={t('market.community.projectHelp')}
        required
        initialFocus
      />
      <TextField
        label={t('market.community.name')}
        value={name}
        onChange={setName}
        error={attempt > 0 ? nameError : null}
        help={t('market.community.nameHelp')}
        required
      />
      <TextField
        label={t('market.publish.version')}
        value={version}
        onChange={setVersion}
        error={attempt > 0 ? versionError : null}
        help={t('market.publish.versionHelp')}
        required
      />
      {errors.length === 0 && (
        <p className={styles.hint}>
          {t('market.community.target', { slug: `@${username}/${n}`, tag: `${n}/v${v}` })}
        </p>
      )}
      {publish.isError && <Denied error={publish.error} />}
      <div className={styles.actions}>
        <button type="submit" className={controls.primary} aria-disabled={publish.isPending ? 'true' : undefined}>
          {publish.isPending ? t('market.publish.busy') : t('market.publish.submit')}
        </button>
      </div>
      <p className={styles.hint}>{t('market.community.after')}</p>
    </form>
  );
}

function Published({ result }: { result: PartVersionDetail }) {
  const { t } = useTranslation();
  const v = result.version;
  // The form (and its focused button) is gone: the result takes the focus.
  const title = useRef<HTMLParagraphElement>(null);
  useEffect(() => {
    title.current?.focus();
  }, []);
  return (
    <div className={styles.dialogForm}>
      <div role="status" className={styles.done}>
        <p className={styles.doneTitle} ref={title} tabIndex={-1}>
          {t('market.community.done', { slug: v.slug, version: v.version })}
        </p>
        <p>
          <Link to={`/-/marketplace/${encodeURIComponent(v.slug)}`}>{t('market.community.view')}</Link>
        </p>
      </div>
    </div>
  );
}
