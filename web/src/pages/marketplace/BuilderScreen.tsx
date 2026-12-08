// /-/marketplace/-/builder (plan 16 §10.1–10.2, §11.4 P3): assemble an
// agent model without a project.
//
// 1. Choose a base (a part of kind `base`: an adapter, a default part set
//    and slots).
// 2. Per slot keep the default, swap in another part of the slot's kind, or
//    leave an optional slot empty; add parts beyond the base.
// 3. "Check" builds it (`POST /api/v1/agent-builder/preview`, writes
//    nothing): the pinned parts with 「公式 / 未審査」 and their capability
//    marks, what differs from the base, the files and the lock digest.
// 4. Save as My Model (a new model, or the next version of the one opened),
//    download the ZIP, or apply a saved version to a project (the builder
//    bot's merge request; 未審査 parts never auto-merge).
//
// `?base=<slug@version>` opens on a base; `?model=<id>&version=<n>` opens a
// saved version (a model is its owner's only; anyone else gets 404). Every
// action needs a check of the same choice first: one line says so.
import { useEffect, useId, useMemo, useRef, useState, type SyntheticEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { Link, useSearchParams } from 'react-router';

import {
  exportZip,
  parseBaseSpec,
  parseSource,
  requireSlug,
  sourceKey,
  splitPinned,
  useBuilderPreview,
  useCreateModel,
  useModels,
  useModelVersions,
  useSaveVersion,
  zipName,
  type BaseSpec,
  type ModelPreview,
  type ModelSource,
  type PinnedPart,
} from '../../api/agentModels';
import { useApi } from '../../api/context';
import { usePartVersion, useParts, type PartSummary } from '../../api/marketplace';
import { SelectField, TextField } from '../../components/Field';
import controls from '../../components/controls.module.css';
import { QueryError } from '../../components/QueryError';
import { SkeletonList } from '../../components/Skeleton';
import { ErrorSummary } from '../../features/CreateDialogs';
import { formatBytes } from '../../features/labels';
import {
  CapabilityMarks,
  ChannelBadge,
  TierBadge,
  kindLabel,
  tierOfSlug,
} from '../../features/marketplace/marks';
import { useDocumentTitle } from '../../hooks/useDocumentTitle';
import { EmptyState } from '../../ui/EmptyState';
import { PageHeader } from '../../ui/PageHeader';
import { Denied } from '../settings/common';
import styles from './Marketplace.module.css';
import { ApplyToProjectForm, ZipButton } from './ModelActions';
import { MARKETPLACE_PATH, MODELS_PATH } from '../../features/marketplace/paths';

/** The model a saved version belongs to, when the builder opened one. */
interface Editing {
  id: number;
  name: string;
  /** The newest version when the screen read it (the save's expected version). */
  latest: number;
  archived: boolean;
  /** The version opened. */
  version: number;
}

/** The choice on screen. */
interface Choice {
  /** `slug@version` of the base; null: none chosen (or a pinned source). */
  base: string | null;
  /** Slot → slug (or `slug@range` as saved) or null (left empty). */
  overrides: Record<string, string | null>;
  additions: string[];
  /** A saved source without a base: the exact versions, shown as they are. */
  pinned: PinnedPart[] | null;
}

const NONE = '-';

/** `slug@version` (a reference, not a sentence). */
const pinnedText = (p: { slug: string; version: string }) => `${p.slug}@${p.version}`;

function choiceOf(source: ModelSource | null, base: string | null): Choice {
  if (source !== null && typeof source.base === 'string') {
    return { base: source.base, overrides: { ...(source.overrides ?? {}) }, additions: [...(source.additions ?? [])], pinned: null };
  }
  if (source !== null && Array.isArray(source.selection)) {
    return { base: null, overrides: {}, additions: [], pinned: source.selection };
  }
  return { base, overrides: {}, additions: [], pinned: null };
}

function sourceOf(c: Choice): ModelSource | null {
  if (c.pinned !== null) return { selection: c.pinned };
  if (c.base === null) return null;
  return { base: c.base, overrides: c.overrides, additions: c.additions };
}

function positiveInt(raw: string | null): number | null {
  if (raw === null || !/^\d{1,9}$/.test(raw)) return null;
  const n = Number(raw);
  return n > 0 ? n : null;
}

export function BuilderScreen() {
  const { t } = useTranslation();
  const [params] = useSearchParams();
  const modelId = positiveInt(params.get('model'));
  const version = positiveInt(params.get('version'));
  const rawBase = (params.get('base') ?? '').trim().slice(0, 200);
  const base = splitPinned(rawBase) === null ? null : rawBase;
  useDocumentTitle(`${t('modelBuilder.title')} · ${t('market.title')}`);
  return (
    <div className={styles.page}>
      <Link to={MARKETPLACE_PATH} className={styles.back}>
        {t('market.back')}
      </Link>
      <PageHeader
        title={t('modelBuilder.title')}
        subtitle={t('modelBuilder.subtitle')}
        actions={
          <Link to={MODELS_PATH} className={controls.button}>
            {t('market.modelsOpen')}
          </Link>
        }
      />
      {modelId !== null && version !== null ? (
        <SavedVersion key={`${String(modelId)}-${String(version)}`} modelId={modelId} version={version} />
      ) : (
        <Builder key={base ?? 'new'} initial={choiceOf(null, base)} editing={null} />
      )}
    </div>
  );
}

/** Opens a saved version: its model (name, newest version, archived) and its source. */
function SavedVersion({ modelId, version }: { modelId: number; version: number }) {
  const { t } = useTranslation();
  const models = useModels();
  const versions = useModelVersions(modelId);
  if (models.isPending || versions.isPending) return <SkeletonList rows={4} />;
  if (models.isError || versions.isError) {
    return (
      <QueryError
        error={models.isError ? models.error : versions.error}
        onRetry={() => {
          void models.refetch();
          void versions.refetch();
        }}
      />
    );
  }
  const model = models.data.models.find((m) => m.id === modelId);
  const saved = versions.data.versions.find((v) => v.version === version);
  const source = saved === undefined ? null : parseSource(saved.source);
  if (model === undefined || saved === undefined || source === null) {
    return (
      <EmptyState
        icon="search"
        reason={t('modelBuilder.versionMissing')}
        hints={[t('modelBuilder.versionMissingHint')]}
        action={
          <Link to={MODELS_PATH} className={controls.button}>
            {t('market.modelsOpen')}
          </Link>
        }
      />
    );
  }
  const editing: Editing = {
    id: model.id,
    name: model.name,
    latest: model.latest_version,
    archived: model.archived_at !== null,
    version,
  };
  return <Builder initial={choiceOf(source, null)} editing={editing} />;
}

function Builder({ initial, editing }: { initial: Choice; editing: Editing | null }) {
  const { t } = useTranslation();
  const catalog = useParts(null, null, '');
  const [choice, setChoice] = useState<Choice>(initial);
  const source = sourceOf(choice);
  const key = source === null ? null : sourceKey(source);
  const preview = useBuilderPreview();
  const [previewed, setPreviewed] = useState<{ key: string; body: ModelPreview } | null>(null);
  // Counts the checks the person pressed: the build's heading takes the focus
  // only after one of them (never when a saved version merely loads).
  const [checks, setChecks] = useState(0);
  const current = previewed !== null && previewed.key === key ? previewed.body : null;
  // The saved version that holds exactly this choice (apply needs one).
  const [saved, setSaved] = useState<{ id: number; name: string; version: number; key: string } | null>(() => {
    const s = sourceOf(initial);
    return editing === null || s === null ? null : { id: editing.id, name: editing.name, version: editing.version, key: sourceKey(s) };
  });
  const update = (next: Choice) => {
    setChoice(next);
    preview.reset();
  };

  if (catalog.isPending) return <SkeletonList rows={4} />;
  if (catalog.isError) {
    return (
      <QueryError
        error={catalog.error}
        onRetry={() => {
          void catalog.refetch();
        }}
      />
    );
  }
  const parts = catalog.data.parts;
  return (
    <>
      {editing !== null && (
        <p className={styles.editing}>
          {t('modelBuilder.editing', { name: editing.name, version: editing.version })}
          {editing.archived && <> {t('modelBuilder.editingArchived')}</>}
        </p>
      )}
      {choice.pinned === null ? (
        <>
          <BaseStep
            parts={parts}
            base={choice.base}
            onChoose={(base) => {
              update({ base, overrides: {}, additions: [], pinned: null });
            }}
          />
          <SlotsStep parts={parts} choice={choice} onChange={update} />
        </>
      ) : (
        <PinnedStep pinned={choice.pinned} />
      )}
      <section className={styles.section} aria-labelledby="builder-check">
        <h2 id="builder-check" className={styles.sectionTitle}>
          {t('modelBuilder.step3')}
        </h2>
        {source === null ? (
          <p className={styles.next}>{t('modelBuilder.chooseBaseFirst')}</p>
        ) : (
          <div className={styles.actions} aria-busy={preview.isPending ? 'true' : undefined}>
            <button
              type="button"
              className={current === null ? controls.primary : controls.button}
              aria-disabled={preview.isPending ? 'true' : undefined}
              onClick={() => {
                if (preview.isPending || key === null) return;
                preview.mutate(source, {
                  onSuccess: (body) => {
                    setPreviewed({ key, body });
                    setChecks((n) => n + 1);
                  },
                });
              }}
            >
              {preview.isPending ? t('modelBuilder.checking') : t('modelBuilder.check')}
            </button>
            {current === null && <span className={styles.next}>{t('modelBuilder.checkFirst')}</span>}
          </div>
        )}
        {/* Always mounted, so the wait is announced when it starts. */}
        <p role="status" className={styles.srOnly}>
          {preview.isPending ? t('modelBuilder.checking') : ''}
        </p>
        {preview.isError && <Denied error={preview.error} />}
      </section>
      {current !== null && source !== null && key !== null && (
        <>
          <BuildResult body={current} choice={choice} focusKey={checks} />
          <ActionsStep
            source={source}
            sourceKey={key}
            body={current}
            editing={editing}
            saved={saved}
            onSaved={setSaved}
          />
        </>
      )}
    </>
  );
}

/** Live, not deprecated parts of a kind. */
function liveOf(parts: readonly PartSummary[], kind: string): PartSummary[] {
  return parts
    .filter((p) => p.kind === kind && p.latest !== null && !p.deprecated)
    .sort((a, b) => a.slug.localeCompare(b.slug));
}

function BaseStep({
  parts,
  base,
  onChoose,
}: {
  parts: readonly PartSummary[];
  base: string | null;
  onChoose: (base: string) => void;
}) {
  const { t } = useTranslation();
  const legend = useId();
  const bases = liveOf(parts, 'base');
  const options = bases.flatMap((p) => (p.latest === null ? [] : [{ pinned: `${p.slug}@${p.latest.version}`, part: p }]));
  // A saved or linked base that is not the newest version stays choosable.
  const extra = base !== null && !options.some((o) => o.pinned === base) ? base : null;
  return (
    <section className={styles.section} aria-labelledby="builder-base">
      <h2 id="builder-base" className={styles.sectionTitle}>
        {t('modelBuilder.step1')}
      </h2>
      {options.length === 0 && extra === null ? (
        <EmptyState
          icon="search"
          compact
          reason={t('modelBuilder.noBases')}
          hints={[t('modelBuilder.noBasesHint')]}
          action={
            <Link to={`${MARKETPLACE_PATH}?kind=base`} className={controls.button}>
              {t('modelBuilder.seeBases')}
            </Link>
          }
        />
      ) : (
        <fieldset className={styles.fieldset}>
          <legend id={legend} className={styles.legend}>
            {t('modelBuilder.baseLegend')}
          </legend>
          <ul className={styles.choices}>
            {options.map(({ pinned, part }) => (
              <BaseRow
                key={pinned}
                pinned={pinned}
                part={part}
                checked={base === pinned}
                onChange={() => {
                  onChoose(pinned);
                }}
              />
            ))}
            {extra !== null && (
              <BaseRow
                pinned={extra}
                part={null}
                checked
                onChange={() => {
                  onChoose(extra);
                }}
              />
            )}
          </ul>
        </fieldset>
      )}
    </section>
  );
}

function BaseRow({
  pinned,
  part,
  checked,
  onChange,
}: {
  pinned: string;
  part: PartSummary | null;
  checked: boolean;
  onChange: () => void;
}) {
  const { t } = useTranslation();
  const id = useId();
  const p = splitPinned(pinned);
  const slug = p?.slug ?? pinned;
  return (
    <li className={checked ? `${styles.choice} ${styles.choiceOn}` : styles.choice}>
      <input
        id={id}
        type="radio"
        name="builder-base"
        className={styles.box}
        checked={checked}
        onChange={onChange}
        aria-describedby={`${id}-about`}
      />
      <div className={styles.choiceBody}>
        <label htmlFor={id} className={styles.choiceLabel}>
          <span className={styles.slug}>{slug}</span> <span className={styles.version}>{p?.version}</span>
        </label>
        <div id={`${id}-about`} className={styles.about}>
          <TierBadge tier={part?.latest?.tier ?? tierOfSlug(slug)} />
          {part?.latest != null && <ChannelBadge channel={part.latest.channel} />}
          {part === null && <span className={styles.muted}>{t('modelBuilder.olderBase')}</span>}
        </div>
      </div>
    </li>
  );
}

/** The parts a slot may take: live parts of its kind. */
function candidatesOf(parts: readonly PartSummary[], kind: string): PartSummary[] {
  return liveOf(parts, kind);
}

function SlotsStep({
  parts,
  choice,
  onChange,
}: {
  parts: readonly PartSummary[];
  choice: Choice;
  onChange: (next: Choice) => void;
}) {
  const { t } = useTranslation();
  const pinned = choice.base === null ? null : splitPinned(choice.base);
  const detail = usePartVersion(pinned?.slug ?? '', pinned?.version ?? null);
  return (
    <section className={styles.section} aria-labelledby="builder-slots">
      <h2 id="builder-slots" className={styles.sectionTitle}>
        {t('modelBuilder.step2')}
      </h2>
      {pinned === null ? (
        <p className={styles.next}>{t('modelBuilder.chooseBaseFirst')}</p>
      ) : detail.isPending ? (
        <SkeletonList rows={3} />
      ) : detail.isError ? (
        <QueryError
          error={detail.error}
          onRetry={() => {
            void detail.refetch();
          }}
        />
      ) : (
        <SlotsOf spec={parseBaseSpec(detail.data.version.manifest)} parts={parts} choice={choice} onChange={onChange} />
      )}
    </section>
  );
}

function SlotsOf({
  spec,
  parts,
  choice,
  onChange,
}: {
  spec: BaseSpec | null;
  parts: readonly PartSummary[];
  choice: Choice;
  onChange: (next: Choice) => void;
}) {
  const { t } = useTranslation();
  const [adding, setAdding] = useState('');
  const addedTitle = useRef<HTMLHeadingElement>(null);
  if (spec === null) return <p className={styles.warning}>{t('modelBuilder.noSpec')}</p>;
  const slotDefaults = new Set(spec.slots.flatMap((s) => (s.default === null ? [] : [s.default])));
  const fixed = [spec.adapter, ...spec.parts.filter((p) => !slotDefaults.has(requireSlug(p)))];
  const inUse = new Set<string>([
    ...spec.parts.map(requireSlug),
    requireSlug(spec.adapter),
    ...Object.values(choice.overrides).flatMap((v) => (v === null ? [] : [requireSlug(v)])),
    ...choice.additions.map(requireSlug),
  ]);
  const addable = parts
    .filter((p) => p.latest !== null && !p.deprecated && p.kind !== 'adapter' && p.kind !== 'base' && !inUse.has(p.slug))
    .sort((a, b) => a.slug.localeCompare(b.slug));
  const setSlot = (slot: string, value: string) => {
    const overrides = Object.fromEntries(Object.entries(choice.overrides).filter(([k]) => k !== slot));
    if (value !== '') overrides[slot] = value === NONE ? null : value;
    onChange({ ...choice, overrides });
  };
  return (
    <>
      <h3 className={styles.subTitle}>{t('modelBuilder.fixedParts')}</h3>
      <ul className={styles.fixed} aria-label={t('modelBuilder.fixedParts')}>
        {fixed.map((r) => (
          <li key={r}>
            <code className={styles.slug}>{r}</code> <TierBadge tier={tierOfSlug(r)} />
          </li>
        ))}
      </ul>
      <h3 className={styles.subTitle}>{t('modelBuilder.slots')}</h3>
      {spec.slots.length === 0 ? (
        <p className={styles.hint}>{t('modelBuilder.noSlots')}</p>
      ) : (
        <div className={styles.slots}>
          {spec.slots.map((s) => {
            const raw = s.name in choice.overrides ? choice.overrides[s.name] : undefined;
            const value = raw === undefined ? '' : raw === null ? NONE : raw;
            const candidates = candidatesOf(parts, s.kind).filter((p) => p.slug !== s.default);
            const unknown = raw !== undefined && raw !== null && !candidates.some((p) => p.slug === raw);
            return (
              <SelectField
                key={s.name}
                label={t('modelBuilder.slotLabel', { name: s.name, kind: kindLabel(t, s.kind) })}
                value={value}
                onChange={(v) => {
                  setSlot(s.name, v);
                }}
              >
                <option value="">
                  {s.default === null ? t('modelBuilder.slotNoDefault') : t('modelBuilder.slotDefault', { slug: s.default })}
                </option>
                {candidates.map((p) => (
                  <option key={p.slug} value={p.slug}>
                    {t('modelBuilder.candidate', {
                      slug: p.slug,
                      version: p.latest?.version ?? '',
                      tier: p.latest?.tier === 'community' ? t('market.tier.community') : t('market.tier.official'),
                    })}
                  </option>
                ))}
                {unknown && typeof raw === 'string' && <option value={raw}>{raw}</option>}
                {s.optional && <option value={NONE}>{t('modelBuilder.slotEmpty')}</option>}
              </SelectField>
            );
          })}
        </div>
      )}
      <h3 className={styles.subTitle} ref={addedTitle} tabIndex={-1}>
        {t('modelBuilder.additions')}
      </h3>
      {choice.additions.length === 0 ? (
        <p className={styles.hint}>{t('modelBuilder.noAdditions')}</p>
      ) : (
        <ul className={styles.fixed} aria-label={t('modelBuilder.additions')}>
          {choice.additions.map((a) => (
            <li key={a}>
              <code className={styles.slug}>{a}</code> <TierBadge tier={tierOfSlug(a)} />{' '}
              <button
                type="button"
                className={controls.button}
                aria-label={t('modelBuilder.removeAdditionOf', { slug: a })}
                onClick={() => {
                  onChange({ ...choice, additions: choice.additions.filter((x) => x !== a) });
                  addedTitle.current?.focus();
                }}
              >
                {t('modelBuilder.removeAddition')}
              </button>
            </li>
          ))}
        </ul>
      )}
      {addable.length > 0 && (
        <div className={styles.addRow}>
          <SelectField
            label={t('modelBuilder.addLabel')}
            value={adding}
            onChange={setAdding}
          >
            <option value="">{t('modelBuilder.addPick')}</option>
            {addable.map((p) => (
              <option key={p.slug} value={p.slug}>
                {t('modelBuilder.addCandidate', {
                  slug: p.slug,
                  kind: kindLabel(t, p.kind),
                  tier: p.latest?.tier === 'community' ? t('market.tier.community') : t('market.tier.official'),
                })}
              </option>
            ))}
          </SelectField>
          <button
            type="button"
            className={controls.button}
            aria-disabled={adding === '' ? 'true' : undefined}
            onClick={() => {
              if (adding === '') return;
              onChange({ ...choice, additions: [...choice.additions, adding] });
              setAdding('');
            }}
          >
            {t('modelBuilder.add')}
          </button>
        </div>
      )}
    </>
  );
}

function PinnedStep({ pinned }: { pinned: PinnedPart[] }) {
  const { t } = useTranslation();
  return (
    <section className={styles.section} aria-labelledby="builder-pinned">
      <h2 id="builder-pinned" className={styles.sectionTitle}>
        {t('modelBuilder.pinnedTitle')}
      </h2>
      <p className={styles.hint}>{t('modelBuilder.pinnedNote')}</p>
      <ul className={styles.fixed} aria-label={t('modelBuilder.pinnedTitle')}>
        {pinned.map((p) => (
          <li key={p.slug}>
            <code className={styles.slug}>{pinnedText(p)}</code> <TierBadge tier={tierOfSlug(p.slug)} />
          </li>
        ))}
      </ul>
    </section>
  );
}

/** The build: what differs from the base, the warnings, the parts with
 * their marks, the files and the lock digest. Its heading takes the focus
 * when a new build arrives (so it is heard). */
function BuildResult({ body, choice, focusKey }: { body: ModelPreview; choice: Choice; focusKey: number }) {
  const { t, i18n } = useTranslation();
  const heading = useRef<HTMLHeadingElement>(null);
  useEffect(() => {
    if (focusKey > 0) heading.current?.focus();
  }, [focusKey]);
  const community = body.parts.filter((p) => tierOfSlug(p.slug) === 'community');
  const widening = body.parts.filter((p) => p.capabilities.includes('permissions'));
  const userPicked = body.selection.filter((s) => s.selected_by === 'user');
  const emptied = Object.entries(choice.overrides).flatMap(([slot, v]) => (v === null ? [slot] : []));
  const bySlug = new Map(body.parts.map((p) => [p.slug, p]));
  return (
    <section className={styles.section} aria-labelledby="builder-result">
      <h2 id="builder-result" className={styles.sectionTitle} ref={heading} tabIndex={-1}>
        {t('modelBuilder.resultTitle')}
      </h2>
      <p className={styles.lead}>{t('modelBuilder.resultLead', { parts: body.parts.length, files: body.files.length })}</p>
      {community.length > 0 && (
        <p className={styles.warning}>
          {t('modelBuilder.communityWarning', { slugs: community.map((p) => p.slug).join(', ') })}
        </p>
      )}
      {widening.map((p) => (
        <p key={p.slug} className={styles.dangerLine}>
          {t('agentBuilder.widens', { slug: p.slug })}
        </p>
      ))}
      {choice.pinned === null && (
        <>
          <h3 className={styles.subTitle}>{t('modelBuilder.diffTitle')}</h3>
          {userPicked.length === 0 && emptied.length === 0 ? (
            <p className={styles.hint}>{t('modelBuilder.diffNone')}</p>
          ) : (
            <ul className={styles.diff} aria-label={t('modelBuilder.diffTitle')}>
              {userPicked.map((s) => (
                <li key={s.slug}>
                  <span className={styles.diffAdded}>{t('modelBuilder.diffPicked')}</span>{' '}
                  <code className={styles.slug}>{pinnedText(s)}</code>
                  {s.reason !== null && <span className={styles.muted}> {s.reason}</span>}
                </li>
              ))}
              {emptied.map((slot) => (
                <li key={`empty-${slot}`}>
                  <span className={styles.diffRemoved}>{t('modelBuilder.diffEmptied')}</span>{' '}
                  {t('modelBuilder.diffEmptiedSlot', { slot })}
                </li>
              ))}
            </ul>
          )}
        </>
      )}
      <h3 className={styles.subTitle}>{t('agentBuilder.partsInBuild')}</h3>
      <ul className={styles.built}>
        {body.selection.map((s) => {
          const p = bySlug.get(s.slug);
          return (
            <li key={s.slug}>
              <span className={styles.slug}>{s.slug}</span>{' '}
              <span className={styles.muted}>
                {t('agentBuilder.kindVersion', { kind: kindLabel(t, p?.kind ?? ''), version: s.version })}
              </span>{' '}
              <TierBadge tier={tierOfSlug(s.slug)} />
              {p !== undefined && <ChannelBadge channel={p.channel} />}
              <CapabilityMarks caps={p?.capabilities ?? []} none={null} />
            </li>
          );
        })}
      </ul>
      <details className={styles.filesBox}>
        <summary>{t('modelBuilder.files', { n: body.files.length })}</summary>
        <ul className={styles.files}>
          {body.files.map((f) => (
            <li key={f.path}>
              <code>{f.path}</code>
              <span className={styles.muted}>{formatBytes(f.bytes, i18n.language)}</span>
            </li>
          ))}
        </ul>
      </details>
      <p className={styles.muted}>
        {t('agentBuilder.lockDigest')} <code className={styles.hash}>{body.lock_digest}</code>
      </p>
    </section>
  );
}

const CONTROL = /\p{Cc}/u;

function ActionsStep({
  source,
  sourceKey: key,
  body,
  editing,
  saved,
  onSaved,
}: {
  source: ModelSource;
  sourceKey: string;
  body: ModelPreview;
  editing: Editing | null;
  saved: { id: number; name: string; version: number; key: string } | null;
  onSaved: (s: { id: number; name: string; version: number; key: string }) => void;
}) {
  const { t } = useTranslation();
  const api = useApi();
  const create = useCreateModel();
  const save = useSaveVersion();
  const [name, setName] = useState('');
  const [attempt, setAttempt] = useState(0);
  const [done, setDone] = useState('');
  // The model new versions go to: the one opened, or the one saved here.
  const target = useMemo(() => {
    if (saved !== null && (editing === null || saved.id !== editing.id || saved.version > editing.latest)) {
      return { id: saved.id, name: saved.name, latest: saved.version };
    }
    if (editing !== null && !editing.archived) return { id: editing.id, name: editing.name, latest: editing.latest };
    return null;
  }, [saved, editing]);
  const n = name.trim();
  const nameError =
    n === '' ? t('modelBuilder.nameEmpty') : Array.from(n).length > 100 || CONTROL.test(n) ? t('modelBuilder.nameInvalid') : null;
  const busy = create.isPending || save.isPending;
  const applicable = saved !== null && saved.key === key ? saved : null;

  const saveNew = (e: SyntheticEvent) => {
    e.preventDefault();
    if (busy) return;
    setAttempt((x) => x + 1);
    if (nameError !== null) return;
    setDone('');
    save.reset();
    create.mutate(
      { name: n, source },
      {
        onSuccess: (r) => {
          onSaved({ id: r.model_id, name: n, version: r.version, key });
          setDone(t('modelBuilder.saved', { name: n, version: r.version }));
        },
      },
    );
  };
  const saveNext = () => {
    if (busy || target === null) return;
    setDone('');
    create.reset();
    save.mutate(
      { id: target.id, expectedVersion: target.latest, source },
      {
        onSuccess: (r) => {
          onSaved({ id: r.model_id, name: target.name, version: r.version, key });
          setDone(t('modelBuilder.saved', { name: target.name, version: r.version }));
        },
      },
    );
  };

  return (
    <section className={styles.section} aria-labelledby="builder-actions">
      <h2 id="builder-actions" className={styles.sectionTitle}>
        {t('modelBuilder.step4')}
      </h2>
      <div className={styles.block}>
        <h3 className={styles.blockTitle}>{t('modelBuilder.saveTitle')}</h3>
        {target !== null && (
          <div className={styles.actions}>
            <button type="button" className={controls.primary} aria-disabled={busy ? 'true' : undefined} onClick={saveNext}>
              {save.isPending
                ? t('modelBuilder.saving')
                : t('modelBuilder.saveVersion', { name: target.name, version: target.latest + 1 })}
            </button>
          </div>
        )}
        {save.isError && <Denied error={save.error} />}
        <form onSubmit={saveNew} noValidate className={styles.dialogForm}>
          <ErrorSummary errors={nameError === null ? [] : [nameError]} attempt={attempt} />
          <TextField
            label={target === null ? t('modelBuilder.name') : t('modelBuilder.nameAsNew')}
            value={name}
            onChange={setName}
            error={attempt > 0 ? nameError : null}
            help={t('modelBuilder.nameHelp')}
            required
          />
          <div className={styles.actions}>
            <button
              type="submit"
              className={target === null ? controls.primary : controls.button}
              aria-disabled={busy ? 'true' : undefined}
            >
              {create.isPending ? t('modelBuilder.saving') : t('modelBuilder.saveNew')}
            </button>
          </div>
        </form>
        {create.isError && <Denied error={create.error} />}
        <div role="status" className={styles.result}>
          {done !== '' && (
            <p>
              {done} <Link to={MODELS_PATH}>{t('market.modelsOpen')}</Link>
            </p>
          )}
        </div>
      </div>
      <div className={styles.block}>
        <h3 className={styles.blockTitle}>{t('modelBuilder.zipTitle')}</h3>
        <p className={styles.hint}>{t('modelBuilder.zipHint')}</p>
        <ZipButton
          label={t('modelBuilder.zip')}
          name={zipName(body.lock_digest)}
          fetchZip={() => exportZip(api, source)}
        />
      </div>
      <div className={styles.block}>
        <h3 className={styles.blockTitle}>{t('modelBuilder.applyTitle')}</h3>
        {applicable === null ? (
          <p className={styles.next}>{t('modelBuilder.applyNeedsSave')}</p>
        ) : (
          <ApplyToProjectForm key={`${String(applicable.id)}-${String(applicable.version)}`} modelId={applicable.id} version={applicable.version} />
        )}
      </div>
    </section>
  );
}
