// A deploy replaces the screen chunks: a tab still running the old app asks
// for a chunk that is gone (404) and must load the new app once instead of
// showing the generic error forever (the retry asked for the same old file).
import { describe, expect, it, vi } from 'vitest';

import {
  reloadForNewBuild,
  withReloadOnStaleChunk,
} from '../src/features/staleBuild';

function memoryStorage(): Storage {
  const m = new Map<string, string>();
  return {
    get length() {
      return m.size;
    },
    clear: () => {
      m.clear();
    },
    getItem: (k) => m.get(k) ?? null,
    key: (i) => [...m.keys()][i] ?? null,
    removeItem: (k) => {
      m.delete(k);
    },
    setItem: (k, v) => {
      m.set(k, v);
    },
  };
}

describe('reloadForNewBuild', () => {
  it('reloads once, then not again within the window (no reload loop)', () => {
    const storage = memoryStorage();
    const reload = vi.fn();
    expect(
      reloadForNewBuild({ storage, now: 1_000, online: true, reload }),
    ).toBe(true);
    expect(
      reloadForNewBuild({ storage, now: 5_000, online: true, reload }),
    ).toBe(false);
    expect(reload).toHaveBeenCalledTimes(1);
  });

  it('reloads again after the window has passed', () => {
    const storage = memoryStorage();
    const reload = vi.fn();
    reloadForNewBuild({ storage, now: 1_000, online: true, reload });
    expect(
      reloadForNewBuild({ storage, now: 1_000 + 60_000, online: true, reload }),
    ).toBe(true);
    expect(reload).toHaveBeenCalledTimes(2);
  });

  it('does not reload while offline (the error with its retry is shown instead)', () => {
    const reload = vi.fn();
    expect(
      reloadForNewBuild({
        storage: memoryStorage(),
        now: 1,
        online: false,
        reload,
      }),
    ).toBe(false);
    expect(reload).not.toHaveBeenCalled();
  });

  it('does not reload when the flag cannot be stored (it could loop)', () => {
    const storage = memoryStorage();
    storage.setItem = () => {
      throw new Error('quota');
    };
    const reload = vi.fn();
    expect(reloadForNewBuild({ storage, now: 1, online: true, reload })).toBe(
      false,
    );
    expect(reload).not.toHaveBeenCalled();
  });
});

describe('withReloadOnStaleChunk', () => {
  it('passes a successful load through', async () => {
    const reload = vi.fn();
    const load = withReloadOnStaleChunk(
      () => Promise.resolve(42),
      () => {
        reload();
        return false;
      },
    );
    await expect(load()).resolves.toBe(42);
    expect(reload).not.toHaveBeenCalled();
  });

  it('reloads on a failed load and never settles (the page is going away)', async () => {
    const load = withReloadOnStaleChunk(
      () =>
        Promise.reject(
          new TypeError('Failed to fetch dynamically imported module'),
        ),
      () => true,
    );
    const settled = vi.fn();
    void load().then(settled, settled);
    await new Promise((r) => setTimeout(r, 10));
    expect(settled).not.toHaveBeenCalled();
  });

  it('rethrows when it did not reload, so the error boundary shows the failure', async () => {
    const error = new TypeError('Failed to fetch dynamically imported module');
    const load = withReloadOnStaleChunk(
      () => Promise.reject(error),
      () => false,
    );
    await expect(load()).rejects.toBe(error);
  });
});
