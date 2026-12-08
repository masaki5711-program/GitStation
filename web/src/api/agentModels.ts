// The marketplace builder and the caller's own agent models (plan 16
// §10.1–10.2, §11.3 P2 routes, §11.4 P3 screens):
// - `POST /api/v1/agent-builder/preview` and `…/export.zip`: a base with
//   slot choices (or a pinned selection) built without a project;
// - `/api/v1/user/agent-models[…]`: list, save (a new model or its next
//   version, compare-and-swap on the newest version), versions, archive,
//   a version's ZIP and "apply to a project" (the builder bot's MR).
// Keys start with ['agentModels']. The server decides every request again:
// a model is its owner's only (anyone else 404), saving and archiving are a
// person's in a web session (this SPA).
import { queryOptions, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';

import { call, type ApiClient } from './client';
import { useApi } from './context';
import type { components } from './schema.gen';

type S = components['schemas'];
export type ModelSource = S['ModelSourceBody'];
export type ModelPreview = S['ModelPreviewBody'];
export type AgentModel = S['AgentModelBody'];
export type AgentModelVersion = S['AgentModelVersionBody'];
export type ModelSaved = S['AgentModelSavedBody'];
export type PinnedPart = S['PinnedPartItem'];
export type BuildCompiled = S['BuildCompiledBody'];

export const modelKeys = {
  all: ['agentModels'] as const,
  list: ['agentModels', 'list'] as const,
  versions: (id: number) => ['agentModels', 'versions', id] as const,
};

export const modelsQuery = (api: ApiClient) =>
  queryOptions({
    queryKey: modelKeys.list,
    queryFn: ({ signal }) => call(() => api.GET('/api/v1/user/agent-models', { signal })),
  });

/** The caller's models, newest first (archived ones included). */
export function useModels(enabled = true) {
  const api = useApi();
  return useQuery({ ...modelsQuery(api), enabled });
}

/** The versions of one model, newest first. */
export function useModelVersions(id: number | null) {
  const api = useApi();
  return useQuery({
    queryKey: modelKeys.versions(id ?? 0),
    enabled: id !== null,
    queryFn: ({ signal }) =>
      call(() =>
        api.GET('/api/v1/user/agent-models/{id}/versions', { signal, params: { path: { id: id ?? 0 } } }),
      ),
  });
}

/** The active models first, then the archived ones (each newest first). */
export function splitArchived(models: readonly AgentModel[]): { active: AgentModel[]; archived: AgentModel[] } {
  return {
    active: models.filter((m) => m.archived_at === null),
    archived: models.filter((m) => m.archived_at !== null),
  };
}

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

/** A saved version's `source` (typed loosely by the API) as a source, or
 * null for anything that is not one of the two shapes. */
export function parseSource(raw: unknown): ModelSource | null {
  if (!isRecord(raw)) return null;
  if (typeof raw.base === 'string') {
    const overrides: Record<string, string | null> = {};
    if (isRecord(raw.overrides)) {
      for (const [k, v] of Object.entries(raw.overrides)) {
        if (typeof v === 'string' || v === null) overrides[k] = v;
      }
    }
    const additions = Array.isArray(raw.additions)
      ? raw.additions.filter((a): a is string => typeof a === 'string')
      : [];
    return { base: raw.base, overrides, additions };
  }
  if (Array.isArray(raw.selection)) {
    const selection: PinnedPart[] = [];
    for (const p of raw.selection) {
      if (isRecord(p) && typeof p.slug === 'string' && typeof p.version === 'string') {
        selection.push({ slug: p.slug, version: p.version });
      }
    }
    return { selection };
  }
  return null;
}

/** The source as sent: empty overrides and additions left out. */
export function normalizeSource(source: ModelSource): ModelSource {
  if (typeof source.base === 'string') {
    const overrides = source.overrides ?? {};
    const additions = source.additions ?? [];
    return {
      base: source.base,
      ...(Object.keys(overrides).length === 0 ? {} : { overrides }),
      ...(additions.length === 0 ? {} : { additions }),
    };
  }
  return { selection: source.selection ?? [] };
}

/** A source's identity (key order and the order of additions ignored), so a
 * preview of the same choice stays valid. */
export function sourceKey(source: ModelSource): string {
  const s = normalizeSource(source);
  if (typeof s.base === 'string') {
    const overrides = Object.entries(s.overrides ?? {}).sort(([a], [b]) => a.localeCompare(b));
    return JSON.stringify(['base', s.base, overrides, [...(s.additions ?? [])].sort()]);
  }
  return JSON.stringify(['selection', [...(s.selection ?? [])].map((p) => `${p.slug}@${p.version}`).sort()]);
}

/** `slug@version` → its two parts (the last `@` splits: a community slug
 * starts with one). */
export function splitPinned(pinned: string): { slug: string; version: string } | null {
  const at = pinned.lastIndexOf('@');
  if (at <= 0) return null;
  return { slug: pinned.slice(0, at), version: pinned.slice(at + 1) };
}

/** The file name the server gives the ZIP (`agent-config-<12 hex>.zip`). */
export function zipName(lockDigest: string): string {
  const hex = lockDigest.startsWith('sha256:') ? lockDigest.slice('sha256:'.length) : lockDigest;
  return `agent-config-${hex.slice(0, 12)}.zip`;
}

export function useBuilderPreview() {
  const api = useApi();
  return useMutation({
    mutationFn: (source: ModelSource) =>
      call(() => api.POST('/api/v1/agent-builder/preview', { body: { source: normalizeSource(source) } })),
  });
}

/** The ZIP of a source (`POST …/export.zip`), as bytes. */
export function exportZip(api: ApiClient, source: ModelSource): Promise<Blob> {
  return call(() =>
    api.POST('/api/v1/agent-builder/export.zip', { body: { source: normalizeSource(source) }, parseAs: 'blob' }),
  );
}

/** The ZIP of a saved version (`GET …/versions/{v}/export.zip`), as bytes. */
export function versionZip(api: ApiClient, id: number, version: number): Promise<Blob> {
  return call(() =>
    api.GET('/api/v1/user/agent-models/{id}/versions/{version}/export.zip', {
      params: { path: { id, version: String(version) } },
      parseAs: 'blob',
    }),
  );
}

function useInvalidateModels() {
  const client = useQueryClient();
  return () => client.invalidateQueries({ queryKey: modelKeys.all });
}

/** Save a new model (its version 1). */
export function useCreateModel() {
  const api = useApi();
  const invalidate = useInvalidateModels();
  return useMutation({
    mutationFn: (v: { name: string; source: ModelSource }) =>
      call(() =>
        api.POST('/api/v1/user/agent-models', { body: { name: v.name, source: normalizeSource(v.source) } }),
      ),
    onSuccess: async () => {
      await invalidate();
    },
  });
}

/** Save the next version of a model (409 FG-AGENT-0023 when another save
 * came first or the model is archived). */
export function useSaveVersion() {
  const api = useApi();
  const invalidate = useInvalidateModels();
  return useMutation({
    mutationFn: (v: { id: number; expectedVersion: number; source: ModelSource }) =>
      call(() =>
        api.POST('/api/v1/user/agent-models/{id}/versions', {
          params: { path: { id: v.id } },
          body: { expected_version: v.expectedVersion, source: normalizeSource(v.source) },
        }),
      ),
    onSuccess: async () => {
      await invalidate();
    },
  });
}

export function useArchiveModel() {
  const api = useApi();
  const invalidate = useInvalidateModels();
  return useMutation({
    mutationFn: (id: number) =>
      call(() => api.POST('/api/v1/user/agent-models/{id}/archive', { params: { path: { id } } })),
    onSuccess: async () => {
      await invalidate();
    },
  });
}

/** Apply a saved version to a project: the builder bot's commit and the MR. */
export function useApplyModel() {
  const api = useApi();
  const client = useQueryClient();
  return useMutation({
    mutationFn: (v: { id: number; version: number; projectId: number }) =>
      call(() =>
        api.POST('/api/v1/user/agent-models/{id}/versions/{version}/apply', {
          params: { path: { id: v.id, version: String(v.version) } },
          body: { project_id: v.projectId },
        }),
      ),
    onSettled: async (_d, _e, v) => {
      await client.invalidateQueries({ queryKey: ['agentBuilder', v.projectId] });
    },
  });
}

/** The answer of "apply to the project at this path": the project the path
 * names and the build, or `not_project` when the path names no project the
 * caller can see (a group, a user, or nothing: the resolve's 404 is shown
 * as it is, with its request id). */
export type AppliedAt =
  | { kind: 'applied'; projectPath: string; compiled: BuildCompiled }
  | { kind: 'not_project' };

/** Resolve a project path, then apply a saved version to it. */
export function useApplyToPath() {
  const api = useApi();
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (v: { id: number; version: number; path: string }): Promise<AppliedAt> => {
      const r = await call(() => api.GET('/api/v1/namespaces/resolve', { params: { query: { path: v.path } } }));
      const projectId = r.project_id;
      if (r.kind !== 'project' || projectId === null || projectId === undefined) return { kind: 'not_project' };
      const compiled = await call(() =>
        api.POST('/api/v1/user/agent-models/{id}/versions/{version}/apply', {
          params: { path: { id: v.id, version: String(v.version) } },
          body: { project_id: projectId },
        }),
      );
      await client.invalidateQueries({ queryKey: ['agentBuilder', projectId] });
      return { kind: 'applied', projectPath: r.canonical_path, compiled };
    },
  });
}

/** One slot of a base (forge-agent `Slot`). */
export interface BaseSlot {
  name: string;
  /** What a replacement must be (skill, agent, rule, …). */
  kind: string;
  /** The default part's slug (one of the base's parts), if any. */
  default: string | null;
  /** Whether the slot may stay empty. */
  optional: boolean;
}

/** A base's own fields (forge-agent `BaseSpec`) as published in its
 * version's manifest. */
export interface BaseSpec {
  /** `slug@range` of the adapter. */
  adapter: string;
  /** `slug@range` each. */
  parts: string[];
  slots: BaseSlot[];
}

/** The slug of a `slug@range` (a community slug starts with `@`). */
export function requireSlug(require: string): string {
  const at = require.indexOf('@', 1);
  return at < 0 ? require : require.slice(0, at);
}

/** A base version's manifest as a spec; null when it has none (a base
 * published before the spec was stored: it must be published again). */
export function parseBaseSpec(manifest: unknown): BaseSpec | null {
  if (!isRecord(manifest) || typeof manifest.adapter !== 'string' || !Array.isArray(manifest.parts)) return null;
  const parts = manifest.parts.filter((p): p is string => typeof p === 'string');
  const slots: BaseSlot[] = [];
  if (Array.isArray(manifest.slots)) {
    for (const s of manifest.slots) {
      if (!isRecord(s) || typeof s.name !== 'string' || typeof s.kind !== 'string') continue;
      slots.push({
        name: s.name,
        kind: s.kind,
        default: typeof s.default === 'string' ? s.default : null,
        optional: s.optional === true,
      });
    }
  }
  return { adapter: manifest.adapter, parts, slots };
}
