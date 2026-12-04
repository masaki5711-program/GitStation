// `/-/connect?redirect_port&state&code_challenge&client_name` (plan 24 P3,
// ADR-0044 §1): the loopback consent `gstn setup` opens. It shows the PC
// name and the port gstn listens on; one press of 「接続する」 writes the
// approval (POST with the session's CSRF token) and the page goes back to
// http://127.0.0.1:<port>/callback with the one-time code. 「キャンセル」 writes
// nothing and tells gstn `access_denied`. Defenses: unframable (forge-web's
// headers), the button works only after a visible, focused second and a
// real arming action (`useArmed`), one press at a time, and only the
// loopback port the page showed is ever navigated to.
import { useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useSearchParams } from 'react-router';

import {
  cancelUrl,
  isLoopbackRedirect,
  parseConsentLink,
  useApproveLoopback,
  type ConsentLink,
} from '../../api/devices';
import { ApiFailure } from '../../api/client';
import { useApi } from '../../api/context';
import { ErrorNotice } from '../../components/ErrorNotice';
import { QueryError } from '../../components/QueryError';
import controls from '../../components/controls.module.css';
import { useDocumentTitle } from '../../hooks/useDocumentTitle';
import { useArmed } from '../confirm/useArmed';
import styles from './Connect.module.css';

export function ConnectPc() {
  const { t } = useTranslation();
  const [search] = useSearchParams();
  const [link] = useState(() => parseConsentLink(search));
  useDocumentTitle(t('connect.title'));
  return (
    <div className={styles.page}>
      <div className={styles.card}>
        <p className={styles.eyebrow}>{t('connect.eyebrow')}</p>
        <h1 className={styles.title}>{t('connect.title')}</h1>
        {link === null ? (
          <section role="alert" className={styles.notice} aria-labelledby="connect-invalid">
            <h2 id="connect-invalid" className={styles.noticeTitle}>
              {t('connect.invalidTitle')}
            </h2>
            <p>{t('connect.invalidBody')}</p>
          </section>
        ) : (
          <Consent link={link} />
        )}
      </div>
    </div>
  );
}

function Consent({ link }: { link: ConsentLink }) {
  const { t } = useTranslation();
  const api = useApi();
  const approve = useApproveLoopback();
  const button = useRef<HTMLButtonElement>(null);
  const { armed, waited, take } = useArmed(button);
  const [tooSoon, setTooSoon] = useState(false);
  const [left, setLeft] = useState<'approved' | 'canceled' | null>(null);
  // The server's redirect named another place than the page showed: never
  // followed, said (it cannot happen unless something is broken).
  const [badRedirect, setBadRedirect] = useState(false);

  const press = () => {
    if (approve.isPending || left !== null) return;
    const accepted = take();
    setTooSoon(!accepted && armed);
    if (!accepted) return;
    approve.mutate(link, {
      onSuccess: (answer) => {
        if (!isLoopbackRedirect(answer.redirect_url, link)) {
          setBadRedirect(true);
          return;
        }
        setLeft('approved');
        api.assign(answer.redirect_url);
      },
    });
  };
  const cancel = () => {
    if (approve.isPending || left !== null) return;
    setLeft('canceled');
    api.assign(cancelUrl(link));
  };

  if (left !== null) {
    return (
      <section role="status" className={styles.done}>
        <h2 className={styles.noticeTitle}>
          {left === 'approved' ? t('connect.doneTitle') : t('connect.canceledTitle')}
        </h2>
        <p>{left === 'approved' ? t('connect.doneBody') : t('connect.canceledBody')}</p>
      </section>
    );
  }

  const ready = armed && !approve.isPending;
  const status = approve.isPending
    ? t('connect.sending')
    : tooSoon
      ? t('connect.tooSoon')
      : armed
        ? t('connect.ready')
        : waited
          ? t('connect.moveToArm')
          : t('connect.waiting');
  const failure = approve.error;
  return (
    <>
      <div className={styles.link} aria-hidden="true">
        <span className={styles.end}>
          <span className={styles.endLabel}>{t('connect.thisPc')}</span>
          <span className={styles.endName}>{link.clientName}</span>
        </span>
        <span className={styles.arrow} />
        <span className={styles.end}>
          <span className={styles.endLabel}>{t('connect.yourAccount')}</span>
          <span className={styles.endName}>{t('app.name')}</span>
        </span>
      </div>
      <p className={styles.hint}>{t('connect.lead')}</p>
      <dl className={styles.facts}>
        <dt>{t('connect.pcName')}</dt>
        <dd data-testid="connect-pc-name">
          <strong>{link.clientName}</strong>
        </dd>
        <dt>{t('connect.port')}</dt>
        <dd data-testid="connect-port">
          <code>
            {link.redirectHost}:{link.redirectPort}
          </code>
        </dd>
        <dt>{t('connect.grants')}</dt>
        <dd>{t('connect.grantsBody')}</dd>
      </dl>
      <p className={styles.hint}>{t('connect.notYours')}</p>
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
      {badRedirect && <ErrorNotice failure={{ kind: 'unexpected', status: null, requestId: null }} />}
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
        <button type="button" className={controls.button} disabled={approve.isPending} onClick={cancel}>
          {t('connect.cancel')}
        </button>
      </div>
      <p id="connect-status" role="status" className={styles.status}>
        {status}
      </p>
    </>
  );
}
