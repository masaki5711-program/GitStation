// A deploy replaces the screen chunks: a tab still running the old app asks
// for a chunk that is gone (404) and must load the new app once instead of
// showing the generic error forever (the retry asked for the same old file).
import { afterEach, describe, expect, it, vi } from 'vitest';

import {
  isChunkLoadError,
  reloadForNewBuild,
  resetReloadingForTests,
  withReloadOnStaleChunk,
} from '../src/features/staleBuild';

afterEach(() => {
  resetReloadingForTests();
  vi.restoreAllMocks();
});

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
  // Each case starts with no reload under way (afterEach resets it).
  it('reloads once, then not again within the window (no reload loop)', () => {
    const storage = memoryStorage();
    const reload = vi.fn();
    expect(
      reloadForNewBuild({ storage, now: 1_000, online: true, reload }),
    ).toBe(true);
    resetReloadingForTests(); // the reloaded page starts fresh
    expect(
      reloadForNewBuild({ storage, now: 5_000, online: true, reload }),
    ).toBe(false);
    expect(reload).toHaveBeenCalledTimes(1);
  });

  it('reloads again after the window has passed', () => {
    const storage = memoryStorage();
    const reload = vi.fn();
    reloadForNewBuild({ storage, now: 1_000, online: true, reload });
    resetReloadingForTests(); // the reloaded page starts fresh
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

describe('isChunkLoadError', () => {
  it('knows the messages browsers give for a module that could not be fetched', () => {
    expect(isChunkLoadError(new TypeError('Failed to fetch dynamically imported module: x.js'))).toBe(true);
    expect(isChunkLoadError(new TypeError('error loading dynamically imported module'))).toBe(true);
    expect(isChunkLoadError(new TypeError('Importing a module script failed.'))).toBe(true);
    expect(isChunkLoadError(new Error('x is not a function'))).toBe(false);
    expect(isChunkLoadError('Failed to fetch dynamically imported module')).toBe(false);
  });
});

describe('reloadForNewBuild while a reload is under way', () => {
  it('answers true without reloading again', () => {
    const storage = memoryStorage();
    const reload = vi.fn();
    reloadForNewBuild({ storage, now: 1_000, online: true, reload });
    expect(reloadForNewBuild({ storage, now: 2_000, online: true, reload })).toBe(true);
    expect(reload).toHaveBeenCalledTimes(1);
  });
});

describe('withReloadOnStaleChunk', () => {
  it('does not reload for a module that throws (a bug), it goes to the error boundary', async () => {
    const error = new Error('x is not a function');
    const reload = vi.fn(() => true);
    const load = withReloadOnStaleChunk(() => Promise.reject(error), reload);
    await expect(load()).rejects.toBe(error);
    expect(reload).not.toHaveBeenCalled();
  });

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

  it('reloads on a chunk that could not be fetched and never settles (the page is going away)', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => undefined);
    const load = withReloadOnStaleChunk(
      () => Promise.reject(new TypeError('Failed to fetch dynamically imported module')),
      () => true,
    );
    const settled = vi.fn();
    void load().then(settled, settled);
    await new Promise((r) => setTimeout(r, 10));
    expect(settled).not.toHaveBeenCalled();
  });

  it('rethrows when it did not reload, so the error boundary shows the failure', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => undefined);
    const error = new TypeError('Failed to fetch dynamically imported module');
    const load = withReloadOnStaleChunk(
      () => Promise.reject(error),
      () => false,
    );
    await expect(load()).rejects.toBe(error);
  });
});
