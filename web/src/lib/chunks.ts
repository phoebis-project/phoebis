/** The router, the path of the tab's address, the tab's reload and its session storage, read by a load alone, so a bundle
 *  without a DOM can import this. */
export interface ReloadEnv {
  answers: () => Promise<boolean>;
  path: () => string;
  reload: () => void;
  storage: () => Pick<Storage, 'getItem' | 'removeItem' | 'setItem'>;
}

const browser: ReloadEnv = {
  // A front ahead of a stopped router answers a 502 of its own, so the status counts.
  answers: () => fetch('/', { cache: 'no-store' }).then((response) => response.ok, () => false),
  path: () => window.location.pathname,
  reload: () => window.location.reload(),
  storage: () => window.sessionStorage,
};

const RELOADED = 'phoebis.chunkReload';

/**
 * Wraps a page chunk's import. An upgrade renames the chunks, so a tab opened before it asks for files the server no
 * longer has; the console reloads once to fetch the current entry. The mark in session storage stops a chunk that is
 * missing after the reload too from reloading for ever: that failure is answered as the error it is. So are two others,
 * which set no mark, so the tab keeps its one reload. While the router does not answer, a reload would replace the
 * console with the browser's own error page. Once the operator has gone to another page, it would discard a draft there.
 */
export function reloadOnChunkFailure<T>(load: () => Promise<T>, env: ReloadEnv = browser): () => Promise<T> {
  return () => {
    const asked = env.path();
    return load().then(
      (module) => {
        try {
          env.storage().removeItem(RELOADED);
        } catch {
          // Without storage there is no mark to clear.
        }
        return module;
      },
      async (error: unknown) => {
        try {
          const storage = env.storage();
          if (storage.getItem(RELOADED) === null && (await env.answers()) && env.path() === asked) {
            storage.setItem(RELOADED, '1');
            env.reload();
            // The fallback stays drawn until the reload replaces the page.
            return await new Promise<T>(() => {});
          }
        } catch {
          // A tab without storage cannot mark a reload, so it never reloads.
        }
        throw error;
      },
    );
  };
}
