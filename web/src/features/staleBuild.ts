// A deploy replaces the hashed screen chunks. A tab still running the old app
// then asks for a chunk that no longer exists (404): React.lazy and Vite's
// preload reject, and a retry would ask for the same old file again. The
// cure is to load the new app (index.html is `no-cache`) — once: a flag in
// sessionStorage (a timestamp, nothing secret) stops a reload loop when the
// failure has another cause, and then the error with its retry is shown.

const KEY = 'gitstation.reloadedForNewBuild';
/** A second failure within this time after a reload is not a stale tab. */
const WINDOW_MS = 30_000;

export interface ReloadDeps {
  storage: Storage;
  now: number;
  online: boolean;
  reload: () => void;
}

function browserDeps(): ReloadDeps {
  return {
    storage: window.sessionStorage,
    now: Date.now(),
    online: navigator.onLine,
    reload: () => {
      window.location.reload();
    },
  };
}

/** Reloads the page to pick up a new build, unless offline or already
 * reloaded for this within `WINDOW_MS`. Returns whether it reloaded. */
export function reloadForNewBuild(deps: ReloadDeps = browserDeps()): boolean {
  if (!deps.online) return false;
  try {
    const last = Number(deps.storage.getItem(KEY));
    if (Number.isFinite(last) && last > 0 && deps.now - last < WINDOW_MS)
      return false;
    deps.storage.setItem(KEY, String(deps.now));
  } catch (e: unknown) {
    // Without the flag a reload could loop: show the error instead.
    console.error('gitstation: cannot record the reload for a new build', e);
    return false;
  }
  deps.reload();
  return true;
}

/** Wraps a chunk loader: a failed load reloads the page once (the promise
 * then never settles — the page is going away); otherwise the failure is
 * passed on to the error boundary. */
export function withReloadOnStaleChunk<T>(
  load: () => Promise<T>,
  reload: () => boolean = () => reloadForNewBuild(),
): () => Promise<T> {
  return () =>
    load().catch((e: unknown) => {
      if (reload()) return new Promise<T>(() => undefined);
      throw e;
    });
}

/** Vite's preload of a chunk's dependencies failed (same cause): reload
 * instead of letting the import throw. */
export function listenForStalePreload(): void {
  window.addEventListener('vite:preloadError', (event) => {
    if (reloadForNewBuild()) event.preventDefault();
  });
}
