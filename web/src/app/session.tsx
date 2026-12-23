import { createContext, useCallback, useContext, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { api, type SessionInfo } from '@/api';
import { ApiError, quietly, SessionNotKept, setHooks } from '@/api/http';
import { Button, Field, Input } from '@/components/ui/primitives';
import { Mark } from '@/components/ui/Mark';
import { messageOf } from '@/lib/format';
import { restForLogin } from '@/lib/pollRest';

export interface SessionState {
  /** Ends the dwell of the toast with this id, so the next one in the queue shows. */
  done: (id: number) => void;
  /** Never rejects: a logout that the router did not carry out keeps the session and queues a failure. */
  logout: () => Promise<void>;
  /** Puts a page's message on the shell's queue as a confirmation. */
  notify: (message: string) => void;
  /**
   * Puts a page's refusal on the shell's queue as a failure that names no route, so no read's recovery takes it down.
   */
  notifyFailure: (message: string) => void;
  sessionId: string;
}

const Ctx = createContext<SessionState | null>(null);
// The queue changes with every toast, so it has a context of its own: a page that reads the session alone does not
// render again for a toast.
const QueueCtx = createContext<ToastItem[]>([]);

/** The toasts waiting, the first one on screen: the transport's failures and refusals and the pages' messages. */
export const useToastQueue = (): ToastItem[] => useContext(QueueCtx);

export interface ToastItem {
  id: number;
  kind: 'confirmation' | 'failure';
  message: string;
  /** The route a failure names, so the read's recovery can take it down; null for anything else. */
  path: string | null;
}

const isConfirmation = (t: ToastItem) => t.kind === 'confirmation';

/**
 * A message already queued adds nothing, and neither does a failure of a route already queued. A confirmation takes
 * the place of a queued confirmation, else the slot behind the toast on screen (a confirmation showing is replaced,
 * a failure showing keeps its turn), ahead of every queued failure. Anything else waits its turn.
 */
function queueToast(queue: ToastItem[], item: ToastItem): ToastItem[] {
  if (queue.some((t) => t.message === item.message || (item.path !== null && t.path === item.path))) return queue;
  if (!isConfirmation(item)) return [...queue, item];
  const replaced = queue.findIndex(isConfirmation);
  if (replaced >= 0) return queue.map((t, i) => (i === replaced ? item : t));
  // The toast on screen keeps its turn: a failure cut short would lose the route it names.
  const slot = queue.length === 0 ? 0 : 1;
  return [...queue.slice(0, slot), item, ...queue.slice(slot)];
}

/** What the session read found: still asking, no session, no answer (its status, 0 when none came), or the session. */
type Probe = 'pending' | 'none' | { noAnswer: number } | SessionInfo;
const sessionOf = (probe: Probe): SessionInfo | null => (typeof probe === 'object' && !('noAnswer' in probe) ? probe : null);

export function SessionProvider({ children }: { children: ReactNode }) {
  const [probe, setProbe] = useState<Probe>('pending');
  // A 401 ended the session in `probe`, which stays there for the children kept under the login.
  const [ended, setEnded] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [queue, setQueue] = useState<ToastItem[]>([]);
  const lastId = useRef(0);

  const push = useCallback((message: string, kind: ToastItem['kind'], path: string | null) => {
    lastId.current += 1;
    const item = { id: lastId.current, kind, message, path };
    setQueue((q) => queueToast(q, item));
  }, []);
  const notify = useCallback((message: string) => push(message, 'confirmation', null), [push]);
  const notifyFailure = useCallback((message: string) => push(message, 'failure', null), [push]);
  const done = useCallback((id: number) => setQueue((q) => q.filter((t) => t.id !== id)), []);
  const dismiss = useCallback((path: string) => setQueue((q) => q.filter((t) => t.path !== path)), []);

  // The card stays drawn while a Retry runs, and an answer that lands after a login went through leaves the session be.
  const probeSession = useCallback(() => {
    const settle = (next: Probe) => setProbe((current) => (sessionOf(current) ? current : next));
    api.getSession().then(
      (s) => settle(s ?? 'none'),
      (e: unknown) => settle({ noAnswer: e instanceof ApiError ? e.status : 0 }),
    );
  }, []);

  useEffect(() => {
    setHooks({
      // The route is named because a page draws several lists, and the operator has to know which one is gone.
      onFailure: ({ message, path, status }) => push(`${path} failed: ${message ?? (status === 0 ? 'the router did not answer' : `the router answered ${status}`)}`, 'failure', path),
      // The server's own wording: the origin check is what answers this status, and its message names the cause.
      onForbidden: notifyFailure,
      onRecovered: dismiss,
      onUnauthorized: () => {
        setNotice('Your session ended, so log in again.');
        setEnded(true);
      },
    });
    probeSession();
  }, [dismiss, notifyFailure, probeSession, push]);

  const logout = useCallback(async () => {
    try {
      await api.logout();
    } catch (e) {
      notifyFailure(`Log out failed, so this browser is still logged in: ${messageOf(e)}`);
      return;
    }
    setNotice(null);
    setEnded(false);
    setProbe('none');
  }, [notifyFailure]);
  const onLoggedIn = useCallback((s: SessionInfo) => {
    // The queue belongs to the session that ended, so the next login starts with none of its toasts.
    setQueue([]);
    setNotice(null);
    setEnded(false);
    setProbe(s);
  }, []);

  // A passive effect, so where a logout takes the ended view down, its polls have unsubscribed before the rest ends. One
  // still subscribed would read then, and its 401 would put the notice of an ended session on the login screen.
  useEffect(() => {
    if (!ended) return;
    restForLogin(true);
    return () => restForLogin(false);
  }, [ended]);

  const session = sessionOf(probe);
  const value = useMemo<SessionState | null>(
    () => (session ? { done, logout, notify, notifyFailure, sessionId: session.sessionId } : null),
    [done, logout, notify, notifyFailure, session],
  );

  if (probe === 'pending')
    return (
      <main className="login">
        <Brand />
      </main>
    );
  if (!session)
    return (
      <LoginScreen
        notice={notice}
        onLoggedIn={onLoggedIn}
        onRetry={probeSession}
        outage={typeof probe === 'object' && 'noAnswer' in probe ? probe.noAnswer : null}
      />
    );
  return (
    <Ctx.Provider value={value}>
      <QueueCtx.Provider value={queue}>{children}</QueueCtx.Provider>
      {ended && <LoginDialog notice={notice} onLoggedIn={onLoggedIn} />}
    </Ctx.Provider>
  );
}

export function useSession(): SessionState {
  const v = useContext(Ctx);
  if (!v) throw new Error('useSession outside SessionProvider');
  return v;
}

/**
 * One row's write, the list read again behind it and the `done` toast before the read where the caller names one. A
 * refusal toasts once, as a failure from here alone, and leaves the list alone: the action runs quietly, so the API
 * layer reports none of its calls. The quiet window closes at the action's first await, so the action starts its
 * write ahead of it.
 */
export function useRun(reload: () => void | Promise<void>): (action: () => Promise<unknown>, done?: string) => Promise<void> {
  const { notify, notifyFailure } = useSession();
  return async (action, done) => {
    try {
      await quietly(action);
    } catch (e) {
      notifyFailure(messageOf(e));
      return;
    }
    if (done) notify(done);
    void reload();
  };
}

function Brand() {
  return (
    <div className="brand">
      <span className="brand__mark" aria-hidden>
        <Mark size={48} />
      </span>
      <span className="brand__name">Phoebis Router</span>
      <p className="brand__couplet">Place every request. Keep every session.</p>
    </div>
  );
}

/** `children` stand between the notice and the refusal of the last login. */
function LoginForm({ autoFocus, children, notice, onLoggedIn }: { autoFocus?: boolean; children?: ReactNode; notice: string | null; onLoggedIn: (s: SessionInfo) => void }) {
  const [secret, setSecret] = useState('');
  const [stay, setStay] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const submit = async () => {
    setBusy(true);
    setError(null);
    try {
      onLoggedIn(await api.login(secret, stay));
    } catch (e) {
      setError(
        e instanceof SessionNotKept
          ? 'The router accepted the secret, but the browser kept no session cookie. The usual causes: a proxy that rewrites the path or drops Set-Cookie, cookies blocked for this site, or a Secure cookie served over plain HTTP.'
          : e instanceof ApiError && e.status === 429
            ? 'Too many failed logins, so try again in a minute.'
            : e instanceof ApiError && e.status === 401
              ? 'That secret does not match.'
              : e instanceof ApiError && e.status === 0
                ? 'The router did not answer.'
                : messageOf(e),
      );
    } finally {
      setBusy(false);
    }
  };
  return (
    <form
      className="login__card card card--padded"
      onSubmit={(e) => {
        e.preventDefault();
        void submit();
      }}
    >
      <Brand />
      <label className="field">
        <span className="field__label">Admin secret</span>
        <Input type="password" autoComplete="current-password" autoFocus={autoFocus} value={secret} onChange={(e) => setSecret(e.target.value)} />
      </label>
      <Field label="Stay logged in" beside hint="Keeps this browser logged in for 30 days, renewed on every visit. A secret rotation ends it earlier.">
        <input type="checkbox" checked={stay} onChange={(e) => setStay(e.target.checked)} />
      </Field>
      {notice && (
        <p className="secondary" role="status">
          {notice}
        </p>
      )}
      {children}
      {error && (
        <p className="pairing__expired" role="alert">
          {error}
        </p>
      )}
      <Button type="submit" variant="primary" disabled={!secret || busy}>
        {busy ? 'Logging in…' : 'Log in'}
      </Button>
    </form>
  );
}

/** `outage` is the status of a session read the router did not answer as 2xx or 401, 0 when no answer came at all. */
export function LoginScreen({ notice, onLoggedIn, onRetry, outage }: { notice: string | null; onLoggedIn: (s: SessionInfo) => void; onRetry: () => void; outage: number | null }) {
  return (
    <main className="login">
      <LoginForm autoFocus notice={notice} onLoggedIn={onLoggedIn}>
        {outage !== null && (
          <div className="row">
            <p className="pairing__expired" role="alert">
              The router did not answer{outage ? ` (${outage})` : ''}.
            </p>
            <Button size="sm" onClick={onRetry}>
              Retry
            </Button>
          </div>
        )}
      </LoginForm>
    </main>
  );
}

/**
 * The login over the view that an ended session leaves mounted. It stays out of the modal stack that the toast draws in
 * the top of, since the toasts of the ended session belong under it. The secret field takes no `autoFocus`: a focus
 * ahead of `showModal` would replace the control that the browser hands the focus back to at the close, and `showModal`
 * focuses the field itself.
 */
function LoginDialog({ notice, onLoggedIn }: { notice: string | null; onLoggedIn: (s: SessionInfo) => void }) {
  const ref = useRef<HTMLDialogElement>(null);
  useLayoutEffect(() => {
    const el = ref.current;
    if (el === null) return;
    const hold = (e: Event) => e.preventDefault();
    // Chromium closes a modal on an Escape without a fresh activation whatever the `cancel` listener did, and the view
    // under this one has no session.
    const reopen = () => {
      if (!el.open) el.showModal();
    };
    el.addEventListener('cancel', hold);
    el.addEventListener('close', reopen);
    el.showModal();
    return () => {
      el.removeEventListener('cancel', hold);
      el.removeEventListener('close', reopen);
      // Closed while it still stands in the document, so the browser hands the focus back to the kept view.
      el.close();
    };
  }, []);
  return (
    <dialog ref={ref} className="login login--over" aria-label="Log in">
      <LoginForm notice={notice} onLoggedIn={onLoggedIn} />
    </dialog>
  );
}
