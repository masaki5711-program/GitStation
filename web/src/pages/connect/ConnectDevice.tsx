// `/-/connect/device[?user_code=]` (plan 24 P3, ADR-0044 §2): the
// device-code fallback for a PC without a local browser. The person types
// the code the PC shows; the page shows what the PC asked (its name, the
// address it asked from, the expiry) and approves or denies. When the PC's
// address is not this browser's — or either is unknown (behind a proxy that
// forwarded none) — approving needs the explicit second confirmation
// (`confirm_other_address`, FG-AUTH-0036): a phished code is approved from
// the victim's browser while the attacker's PC started it.
import { useId, useRef, useState, type ReactNode, type SyntheticEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { useSearchParams } from 'react-router';

import { normalizeUserCode, useDecide, usePending, type Pending } from '../../api/devices';
import { ApiFailure } from '../../api/client';
import { ErrorNotice } from '../../components/ErrorNotice';
import { Loading } from '../../components/Loading';
import { QueryError } from '../../components/QueryError';
import controls from '../../components/controls.module.css';
import { formatDateTime } from '../../features/labels';
import { useDocumentTitle } from '../../hooks/useDocumentTitle';
import { useArmed } from '../confirm/useArmed';
import styles from './Connect.module.css';

export function ConnectDevice() {
  const { t } = useTranslation();
  const [search] = useSearchParams();
  const [typed, setTyped] = useState(() => search.get('user_code') ?? '');
  // A `?user_code=` is looked up on load only when it is a well-formed code;
  // anything else waits in the field for the person to press 「次へ」 (every
  // failed lookup costs the person's budget, FG-WEB-0010).
  const [code, setCode] = useState<string | null>(() => normalizeUserCode(search.get('user_code') ?? ''));
  const [attempt, setAttempt] = useState(0);
  useDocumentTitle(t('connectDevice.title'));
  const invalid = normalizeUserCode(typed) === null;
  const inputId = useId();

  const submit = (e: SyntheticEvent) => {
    e.preventDefault();
    setAttempt((x) => x + 1);
    const next = normalizeUserCode(typed);
    if (next !== null) setCode(next);
  };
  return (
    <div className={styles.page}>
      <div className={styles.card}>
        <p className={styles.eyebrow}>{t('connect.eyebrow')}</p>
        <h1 className={styles.title}>{t('connectDevice.title')}</h1>
        {code === null ? (
          <form onSubmit={submit} noValidate className={styles.form}>
            <p className={styles.hint}>{t('connectDevice.lead')}</p>
            <div className={controls.field}>
              <label htmlFor={inputId} className={controls.label}>
                {t('connectDevice.code')}
              </label>
              <input
                id={inputId}
                className={`${controls.input} ${styles.codeInput}`}
                value={typed}
                autoComplete="off"
                autoCapitalize="characters"
                spellCheck={false}
                placeholder={t('connectDevice.placeholder')}
                aria-invalid={attempt > 0 && invalid ? 'true' : undefined}
                aria-describedby={`${inputId}-help`}
                onChange={(e) => {
                  setTyped(e.target.value);
                }}
              />
              <p id={`${inputId}-help`} className={controls.help}>
                {t('connectDevice.codeHelp')}
              </p>
              {attempt > 0 && invalid && <p className={controls.fieldError}>{t('connectDevice.codeInvalid')}</p>}
            </div>
            <button type="submit" className={controls.primary}>
              {t('connectDevice.next')}
            </button>
          </form>
        ) : (
          <Lookup
            code={code}
            onAgain={() => {
              setCode(null);
              setTyped('');
              setAttempt(0);
            }}
          />
        )}
      </div>
    </div>
  );
}

function Lookup({ code, onAgain }: { code: string; onAgain: () => void }) {
  const { t } = useTranslation();
  const pending = usePending(code);
  const again = (
    <button type="button" className={controls.button} onClick={onAgain}>
      {t('connectDevice.again')}
    </button>
  );
  if (pending.isPending) return <Loading />;
  if (pending.isError) {
    const e = pending.error;
    const f = e instanceof ApiFailure && e.failure.kind === 'api' ? e.failure : null;
    return (
      <>
        {f === null ? <QueryError error={e} /> : <ErrorNotice failure={f} />}
        <div className={styles.buttons}>{again}</div>
      </>
    );
  }
  return <Decide code={code} pending={pending.data} again={again} />;
}

function Decide({ code, pending, again }: { code: string; pending: Pending; again: ReactNode }) {
  const { t, i18n } = useTranslation();
  const decide = useDecide();
  const button = useRef<HTMLButtonElement>(null);
  const { armed, waited, take } = useArmed(button);
  const [tooSoon, setTooSoon] = useState(false);
  const [confirmed, setConfirmed] = useState(false);
  const confirmId = useId();
  const elsewhere = pending.address_differs;

  if (decide.isSuccess) {
    const approved = decide.data.state === 'approved';
    return (
      <section role="status" className={styles.done}>
        <h2 className={styles.noticeTitle}>
          {approved ? t('connectDevice.approvedTitle') : t('connectDevice.deniedTitle')}
        </h2>
        <p>{approved ? t('connectDevice.approvedBody') : t('connectDevice.deniedBody')}</p>
      </section>
    );
  }

  const blocked = elsewhere && !confirmed;
  const ready = armed && !decide.isPending && !blocked;
  const press = () => {
    if (decide.isPending || blocked) return;
    const accepted = take();
    setTooSoon(!accepted && armed);
    if (!accepted) return;
    decide.mutate({ userCode: code, approve: true, confirmOtherAddress: elsewhere && confirmed });
  };
  // Deny needs no arming: refusing can never connect a PC (a clickjacked
  // deny costs the person a retry on the PC, nothing more).
  const deny = () => {
    if (decide.isPending) return;
    decide.mutate({ userCode: code, approve: false, confirmOtherAddress: false });
  };
  const status = decide.isPending
    ? t('connect.sending')
    : blocked
      ? t('connectDevice.confirmFirst')
      : tooSoon
        ? t('connect.tooSoon')
        : armed
          ? t('connect.ready')
          : waited
            ? t('connect.moveToArm')
            : t('connect.waiting');
  const failure = decide.error;
  return (
    <>
      <div className={styles.link} aria-hidden="true">
        <span className={styles.end}>
          <span className={styles.endLabel}>{t('connect.thisPc')}</span>
          <span className={styles.endName}>{pending.client_name}</span>
        </span>
        <span className={styles.arrow} />
        <span className={styles.end}>
          <span className={styles.endLabel}>{t('connect.yourAccount')}</span>
          <span className={styles.endName}>{t('app.name')}</span>
        </span>
      </div>
      <dl className={styles.facts}>
        <dt>{t('connect.pcName')}</dt>
        <dd data-testid="connect-pc-name">
          <strong>{pending.client_name}</strong>
        </dd>
        <dt>{t('connectDevice.code')}</dt>
        <dd>
          <span className={styles.code}>{code}</span>
        </dd>
        <dt>{t('connectDevice.address')}</dt>
        <dd data-testid="connect-address">
          {pending.requested_ip === null ? t('connectDevice.addressUnknown') : <code>{pending.requested_ip}</code>}
        </dd>
        <dt>{t('connectDevice.expires')}</dt>
        <dd>{formatDateTime(pending.expires_at, i18n.language)}</dd>
        <dt>{t('connect.grants')}</dt>
        <dd>{t('connect.grantsBody')}</dd>
      </dl>
      {elsewhere && (
        <div className={styles.warning} role="note" aria-labelledby={`${confirmId}-title`}>
          <p id={`${confirmId}-title`}>
            <strong>
              {pending.requested_ip === null ? t('connectDevice.unknownTitle') : t('connectDevice.elsewhereTitle')}
            </strong>
          </p>
          <p>{t('connectDevice.elsewhereBody')}</p>
          <label className={controls.choiceLabel}>
            <input
              type="checkbox"
              checked={confirmed}
              onChange={(e) => {
                setConfirmed(e.target.checked);
              }}
            />
            {t('connectDevice.confirmOther')}
          </label>
        </div>
      )}
      {failure !== null &&
        (failure instanceof ApiFailure ? (
          failure.failure.kind === 'unauthenticated' ? (
            <QueryError error={failure} />
          ) : (
            <ErrorNotice failure={failure.failure} />
          )
        ) : (
          <ErrorNotice failure={{ kind: 'unexpected', status: null, requestId: null }} />
        ))}
      <div className={styles.buttons}>
        <button
          type="button"
          ref={button}
          className={controls.primary}
          aria-disabled={!ready}
          aria-describedby="connect-status"
          onClick={press}
        >
          {t('connect.connect')}
        </button>
        <button type="button" className={controls.button} disabled={decide.isPending} onClick={deny}>
          {t('connectDevice.deny')}
        </button>
        {again}
      </div>
      <p id="connect-status" role="status" className={styles.status}>
        {status}
      </p>
    </>
  );
}
