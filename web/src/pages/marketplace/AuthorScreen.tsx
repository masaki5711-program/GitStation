// /-/marketplace/-/author (plan 16 §11.2 P1, ADR-0032 Amendment 2026-12-07
// P1): "部品を作る" — a person writes a part in the browser: the kind
// (skill, command, agent, rule), the name, one line of description and the
// Markdown body. The server writes the narrow front matter and part.toml;
// the screen shows them and the publication's verdict live (the check
// route writes nothing; it runs a moment after the typing stops). Publish
// writes the part into the person's private `<user>/agent-parts` and
// publishes it as an unreviewed community version. `?name=<name>` edits a
// part: the latest version is read back and the version bumped (the kind
// stays). A refusal shows the server's user_message and request id.
import { useEffect, useRef, useState, type SyntheticEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { Link, useSearchParams } from 'react-router';

import {
  AUTHOR_KINDS,
  COMMUNITY_NAME,
  hasCommunityNamespace,
  useAuthor,
  useDraftCheck,
  useLatestDraft,
  type Authored,
  type AuthorKind,
  type PartDraft,
} from '../../api/marketplace';
import { SelectField, TextField } from '../../components/Field';
import controls from '../../components/controls.module.css';
import { QueryError } from '../../components/QueryError';
import { SkeletonList } from '../../components/Skeleton';
import { ErrorSummary } from '../../features/CreateDialogs';
import { kindLabel } from '../../features/marketplace/marks';
import { useDocumentTitle } from '../../hooks/useDocumentTitle';
import { useSession } from '../../session/session';
import { PageHeader } from '../../ui/PageHeader';
import { Denied } from '../settings/common';
import styles from './Marketplace.module.css';
import { MARKETPLACE_PATH } from './MarketplaceScreen';

const VERSION = /^\d+\.\d+\.\d+$/;
/** The server's limits (forge_marketplace::authoring). */
const MAX_DESCRIPTION = 300;
const MAX_BODY_BYTES = 64 * 1024;
/** The check runs this long after the last keystroke. */
export const CHECK_DELAY_MS = 600;

const EMPTY: PartDraft = { kind: 'skill', name: '', description: '', body: '', version: '1.0.0' };

export function AuthorScreen() {
  const { t } = useTranslation();
  const session = useSession();
  const [params] = useSearchParams();
  const name = (params.get('name') ?? '').trim().slice(0, 64);
  const editing = name !== '' && COMMUNITY_NAME.test(name);
  const username = session.user.username;
  useDocumentTitle(t('market.author.title'));
  const latest = useLatestDraft(editing && hasCommunityNamespace(username) ? username : '', editing ? name : '');
  return (
    <div className={styles.page}>
      <PageHeader title={t('market.author.title')} subtitle={t('market.author.subtitle')} />
      <p>
        <Link to={MARKETPLACE_PATH}>{t('market.back')}</Link>
      </p>
      {!hasCommunityNamespace(username) ? (
        <p className={styles.warning}>{t('market.community.noNamespace', { user: username })}</p>
      ) : !editing ? (
        <AuthorForm username={username} initial={EMPTY} existing={false} />
      ) : latest.isPending ? (
        <SkeletonList rows={3} />
      ) : latest.isError ? (
        <QueryError
          error={latest.error}
          onRetry={() => {
            void latest.refetch();
          }}
        />
      ) : (
        <AuthorForm
          key={latest.data?.version ?? 'new'}
          username={username}
          initial={latest.data ?? { ...EMPTY, name }}
          existing={latest.data !== null}
        />
      )}
    </div>
  );
}

/** `value`, once it has stayed the same for `ms`. */
function useSettled<T>(value: T, ms: number): T {
  const [settled, setSettled] = useState(value);
  useEffect(() => {
    const timer = window.setTimeout(() => {
      setSettled(value);
    }, ms);
    return () => {
      window.clearTimeout(timer);
    };
  }, [value, ms]);
  return settled;
}

function AuthorForm({ username, initial, existing }: { username: string; initial: PartDraft; existing: boolean }) {
  const { t } = useTranslation();
  const author = useAuthor();
  const [kind, setKind] = useState<AuthorKind>(initial.kind);
  const [name, setName] = useState(initial.name);
  const [description, setDescription] = useState(initial.description);
  const [body, setBody] = useState(initial.body);
  const [version, setVersion] = useState(initial.version);
  const [attempt, setAttempt] = useState(0);
  const n = name.trim();
  const d = description.trim();
  const v = version.trim();
  const bodyBytes = new TextEncoder().encode(body).length;
  const nameError = n === '' ? t('market.community.nameEmpty') : COMMUNITY_NAME.test(n) ? null : t('market.community.nameInvalid');
  const descriptionError =
    d === ''
      ? t('market.author.descriptionEmpty')
      : d.length > MAX_DESCRIPTION || /[\r\n]/.test(d)
        ? t('market.author.descriptionInvalid', { max: MAX_DESCRIPTION })
        : null;
  const bodyError =
    body.trim() === '' ? t('market.author.bodyEmpty') : bodyBytes > MAX_BODY_BYTES ? t('market.author.bodyTooLong') : null;
  const versionError =
    v === '' ? t('market.publish.versionEmpty') : VERSION.test(v) ? null : t('market.publish.versionInvalid');
  const errors = [nameError, descriptionError, bodyError, versionError].filter((e): e is string => e !== null);
  const draft: PartDraft = { kind, name: n, description: d, body, version: v };
  // The server's verdict, once the typing has stopped and the shape is right.
  const settled = useSettled(errors.length === 0 ? draft : null, CHECK_DELAY_MS);
  const check = useDraftCheck(settled);
  const submit = (e: SyntheticEvent) => {
    e.preventDefault();
    if (author.isPending) return;
    setAttempt((x) => x + 1);
    if (errors.length > 0) return;
    author.mutate({ user: username, draft });
  };
  if (author.isSuccess) return <AuthoredResult result={author.data} />;
  return (
    <form onSubmit={submit} noValidate className={styles.dialogForm}>
      <p className={styles.hint}>{t('market.author.explain')}</p>
      <ErrorSummary errors={errors} attempt={attempt} />
      {existing ? (
        <p>{t('market.author.editing', { slug: `@${username}/${n}`, kind: kindLabel(t, kind), version: v })}</p>
      ) : (
        <>
          <SelectField
            label={t('market.author.kind')}
            value={kind}
            onChange={(x) => {
              const k = AUTHOR_KINDS.find((a) => a === x);
              if (k !== undefined) setKind(k);
            }}
          >
            {AUTHOR_KINDS.map((k) => (
              <option key={k} value={k}>
                {kindLabel(t, k)}
              </option>
            ))}
          </SelectField>
          <TextField
            label={t('market.community.name')}
            value={name}
            onChange={setName}
            error={attempt > 0 ? nameError : null}
            help={t('market.author.nameHelp', { user: username })}
            required
          />
        </>
      )}
      <TextField
        label={t('market.author.description')}
        value={description}
        onChange={setDescription}
        error={attempt > 0 ? descriptionError : null}
        help={t('market.author.descriptionHelp')}
        required
      />
      <BodyField value={body} onChange={setBody} error={attempt > 0 ? bodyError : null} />
      <TextField
        label={t('market.publish.version')}
        value={version}
        onChange={setVersion}
        error={attempt > 0 ? versionError : null}
        help={t('market.publish.versionHelp')}
        required
      />
      <Verdict pending={settled !== null && check.isFetching} check={check} idle={settled === null} />
      {author.isError && <Denied error={author.error} />}
      <div className={styles.actions}>
        <button type="submit" className={controls.primary} aria-disabled={author.isPending ? 'true' : undefined}>
          {author.isPending ? t('market.publish.busy') : t('market.author.submit')}
        </button>
      </div>
      <p className={styles.hint}>{t('market.community.after')}</p>
    </form>
  );
}

function BodyField({
  value,
  onChange,
  error,
}: {
  value: string;
  onChange: (value: string) => void;
  error: string | null;
}) {
  const { t } = useTranslation();
  const help = 'author-body-help';
  const err = 'author-body-error';
  return (
    <div className={controls.field}>
      <label htmlFor="author-body" className={controls.label}>
        {t('market.author.body')}
      </label>
      <textarea
        id="author-body"
        className={controls.input}
        rows={16}
        value={value}
        spellCheck={false}
        required
        aria-invalid={error ? true : undefined}
        aria-describedby={error ? `${help} ${err}` : help}
        onChange={(e) => {
          onChange(e.target.value);
        }}
      />
      <p id={help} className={controls.help}>
        {t('market.author.bodyHelp')}
      </p>
      {error ? (
        <p id={err} className={controls.fieldError}>
          {error}
        </p>
      ) : null}
    </div>
  );
}

/** The check's answer, read aloud when it changes. */
function Verdict({
  pending,
  idle,
  check,
}: {
  pending: boolean;
  idle: boolean;
  check: ReturnType<typeof useDraftCheck>;
}) {
  const { t } = useTranslation();
  const data = idle ? undefined : check.data;
  return (
    <section className={styles.block} aria-labelledby="author-verdict">
      <h2 id="author-verdict" className={styles.blockTitle}>
        {t('market.author.verdict')}
      </h2>
      <div role="status" aria-live="polite">
        {idle ? (
          <p className={styles.hint}>{t('market.author.verdictIdle')}</p>
        ) : pending || data === undefined ? (
          check.isError ? null : (
            <p className={styles.hint}>{t('market.author.checking')}</p>
          )
        ) : data.publishable ? (
          <p>{t('market.author.publishable', { slug: data.slug })}</p>
        ) : (
          <>
            <p className={styles.warning}>{t('market.author.problems', { count: data.problems.length })}</p>
            <ul aria-label={t('market.author.problemsLabel')}>
              {data.problems.map((p, i) => (
                <li key={`${p.reason}-${String(i)}`}>
                  {p.message} <code>{p.error_code}</code> <code>{p.reason}</code>
                  {p.subject !== null && <> — {p.subject}</>}
                </li>
              ))}
            </ul>
          </>
        )}
      </div>
      {!idle && check.isError && <Denied error={check.error} />}
      {data !== undefined && (
        <details>
          <summary>{t('market.author.files')}</summary>
          {data.files.map((f) => (
            <div key={f.path}>
              <p>
                <code>{f.path}</code>
              </p>
              <pre className={styles.hint}>{f.content}</pre>
            </div>
          ))}
        </details>
      )}
    </section>
  );
}

function AuthoredResult({ result }: { result: Authored }) {
  const { t } = useTranslation();
  const v = result.version.version;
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
        <p>{t('market.author.where', { project: result.project_path, tag: result.tag })}</p>
        <p>
          <Link to={`/-/marketplace/${encodeURIComponent(v.slug)}`}>{t('market.community.view')}</Link>
        </p>
      </div>
    </div>
  );
}
