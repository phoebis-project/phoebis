import type { ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { createMemoryRouter, MemoryRouter, RouterProvider } from 'react-router-dom';
import { api } from '@/api';
import { decodeSettings, effectiveLabel } from '@/api/decode';
import { call, noteBuild, SessionNotKept } from '@/api/http';
import { routes } from '@/app/App';
import { SessionProvider } from '@/app/session';
import { AppSettingsProvider } from '@/app/settings';
import { installClock } from '@/lib/clock';
import { planLabel } from '@/lib/quota';
import { installMockClock } from '@/mock';
import { SETTINGS_WIRE } from '@/mock/operations';
import { ALL_ROLLUPS, DELETED_HOLDER_GENERATION, REQUEST_EVENTS, REQUESTS } from '@/mock/requests';
import { SETTINGS_SAMPLE } from '@/mock/samples';
import { DELETED_HOLDER_END } from '@/mock/time';
import { fakeClock } from './clock';

export { api, decodeSettings, DELETED_HOLDER_END, DELETED_HOLDER_GENERATION, effectiveLabel, planLabel, SessionNotKept, SETTINGS_WIRE };
// The console's routes and the page load's error element, so a check reads which routes carry it.
export { routes };
export { PageLoadFailed } from '@/components/ui/primitives';
// The transport itself, for the check that needs its 401 path, which no mock call takes.
export { call };
// The fold the Cost section sums its groups by, so a check reads the totals the page draws from one derivation.
export { sumGroups } from '@/api/fold';
export { AttentionRows } from '@/components/AttentionRows';
// The Sessions view's codec, so a check reads a session link's query as the view reads it, whatever order the keys
// stand in.
export { SESSIONS_CODEC } from '@/lib/address';
export { MAX_BURN_LINES, NATIVE_SUBSET, shareHint } from '@/lib/analytics';
// The model item's sentence, so the attention line's check reads its title against the story's own detail.
export { attentionDetail } from '@/lib/attention';
export { default as React } from 'react';
export { AttemptCount, AttemptTrail } from '@/components/ui/AttemptTrail';
// The cost panels a check mounts alone, on a cost model the mock does not answer.
export { PeakBand } from '@/components/costs/PeakBand';
export { PlanRates } from '@/components/costs/PlanRates';
export { WindowsByTier } from '@/components/costs/WindowsByTier';
export { Expert, Field, GroupedDialog, GroupLink, Input, PageLink, SwitchedNumber, Toggle } from '@/components/ui/primitives';
// The figures and the model form a Dashboard check computes its expectation from, so the check and the page read one
// derivation; the cost reference's and the About card's checks read theirs the same way.
export { anchorTier, bandSentence, fullWindowsAWeek, inBand, nextLocalChange, ratesOf, regimeClients, regimeNames, regimeTitle, regimeWord, revisionAt, shareIn, smallestTier, tierCapacity, tierGroups, tierOrder, weekScale, weightOf, withRegime } from '@/lib/costs';
// The Cache miss reasons, their labels and short words in the page's order, so the filter and Analytics table checks
// read the words the pages draw.
export { CACHE_MISS_REASONS, missLabel, missShort } from '@/lib/cache';
// The strip's model and its buttons' names, so a card check spells the stations a record draws and the names a reader
// hears from the derivation the strip reads.
export { leafName, STATION_KINDS, stationModel, stationName, terminusName } from '@/lib/decisionStrip';
export { earlierHolderLabel, fmtAbsolute, fmtCompact, fmtInt, fmtPct, fmtPeriodEnd, fmtRelative, fmtShare, fmtUsd, fmtWeek, shortModel, spanText, undatedModel, weekShort } from '@/lib/format';
// Every kind the Kinds list offers, so the Kinds link check mounts an address that lists every kind.
export { ALL_KINDS } from '@/lib/kinds';
// The pace mark's offset, so the check and the meter place it by one arithmetic.
export { remainingTimeShare } from '@/lib/quota';
// The projection's phrase, its burn and the span it spells, so a check computes the words a window draws from the one
// derivation the pages draw them from, at the instant the page read.
export { burnWords, minuteSpan, projectionParts, projectionWords } from '@/lib/quota';
// A request's native unit, so a check picks the rows it reads by the rule the Cost cell draws them by.
export { costUnitOf } from '@/lib/requests';
// The drawer's widenings, so a check reads the drawer's links against the addresses the page builds them from.
export { requestsWiden } from '@/lib/requestsLink';
export { fmtWindows, ringFigures } from '@/lib/rings';
// The walk's words, so a card check reads a popover's column and its title as the console words them.
export { keyWord, STEP_NAME, words } from '@/lib/routingLog';
// The legend's words, so the shell's check reads the popover against the one source the console draws it from.
export { UNIT_LABEL, UNIT_LEGEND, UNIT_LEGEND_NOTE, WEEK_LABEL, WEEK_POSITIONS, weekOf } from '@/lib/unit';
export const MOCK_VERSION = SETTINGS_SAMPLE.about.version;
export const requestEvents = REQUEST_EVENTS;
export const requests = REQUESTS;
// The mock's raw hourly rows, so a check can read the story itself rather than a page's derivation of it.
export const rollups = ALL_ROLLUPS;

// One clock for the whole run, live until a mount freezes it, so a check that moves time moves every timer a page
// armed through the clock module and none of the real ones the settles wait on.
const fake = fakeClock();
installClock(fake);
// A mock answer lands on the tick that reaches it or after its real latency, whichever comes first. A frozen clock
// arms no window timer, so the real wait keeps a mount's settle seeing its reads answer, and the tick lets a check that
// steps the clock read the answer with no real wait. The pages' own timers stay on the harness clock alone.
installMockClock({
  now: () => fake.now(),
  setTimeout: (fn, ms) => {
    let real = 0;
    const faked = fake.setTimeout(() => {
      window.clearTimeout(real);
      fn();
    }, ms);
    real = window.setTimeout(() => {
      fake.clearTimeout(faked);
      fn();
    }, ms);
    return faked;
  },
});

/**
 * Moves a frozen clock by `ms`, firing each timer due inside the span at its own deadline; on a live clock it
 * throws, so a check that forgot `mount(path, { now })` fails at once instead of racing real time.
 */
export const tick = (ms: number) => fake.tick(ms);

/** Fails a call of `path` in the transport: a router that never answers where `status` is 0, else a refusal. */
const refused = (path: string, message: string, status: number, report: 'all' | 'none' | 'quiet'): Promise<never> => {
  const wire = globalThis.fetch;
  globalThis.fetch = () => (status === 0 ? Promise.reject(new TypeError(message)) : Promise.resolve(new Response(JSON.stringify({ error: message }), { status })));
  try {
    // `call` reaches `fetch` before its first await, so no other call meets the stand-in.
    return call<never>('GET', path, undefined, { report });
  } finally {
    globalThis.fetch = wire;
  }
};

// The transport sends these with no failure hook, since the login and the session provider report their refusals.
const UNREPORTED = ['getSession', 'login', 'logout'];

/**
 * Fails one mock call through the transport: the rejection reaches the page's `useAsync`, and the transport reports
 * the failure to the shell's toast. The override puts the original method back as it fires, so a retry reads the mock
 * again. `network` fails it as a router that never answered, with status 0. Otherwise the refusal carries `status`,
 * 503 unless one is given. `quiet` fails one of the dialogs' writes, which the transport sends quiet, so its refusal
 * reaches no toast.
 */
export const failNextCall = (name: string, path: string, message: string, options: { network?: boolean; quiet?: boolean; status?: number } = {}) => {
  const mock = api as unknown as Record<string, () => unknown>;
  const original = mock[name].bind(api);
  const status = options.network ? 0 : (options.status ?? 503);
  const report = UNREPORTED.includes(name) ? 'none' : options.quiet ? 'quiet' : 'all';
  mock[name] = () => {
    mock[name] = original;
    return refused(path, message, status, report);
  };
};

/** Feeds the transport a router build other than the bundle's, so the shell's banner is on the smoke. */
export const mismatchBuild = (): void => noteBuild('0000000000000000000000000000000000000000');

/**
 * Fails every call of the named methods, keyed to the route each one reads, the way an outage of the store
 * behind them fails them all at once. `recover` lets calls through again and records each one's arguments, so a
 * check can tell which reads a retry made; `restore` puts the original methods back.
 */
export const failCalls = (routes: Record<string, string>, message: string) => {
  const mock = api as unknown as Record<string, (...args: unknown[]) => unknown>;
  const originals = Object.fromEntries(Object.keys(routes).map((name) => [name, mock[name]]));
  const calls: Record<string, unknown[][]> = Object.fromEntries(Object.keys(routes).map((name) => [name, []]));
  let down = true;
  for (const [name, path] of Object.entries(routes)) {
    mock[name] = (...args: unknown[]) => {
      if (!down) {
        calls[name].push(args);
        return originals[name].apply(api, args);
      }
      return refused(path, message, 503, 'all');
    };
  }
  return {
    calls,
    recover: () => {
      down = false;
    },
    restore: () => {
      for (const name of Object.keys(routes)) mock[name] = originals[name];
    },
  };
};

/**
 * Holds the next call to the named mock method behind a promise until `release()` resolves it, the way a slow
 * upstream answer lands after the caller has moved on. A recording pass-through replaces the method as soon as
 * the held call is made, so a later call is never blocked behind it; every call from then on, the held one
 * included, is recorded with its arguments in the returned `calls` list, as `failCalls`'s `recover` records them,
 * until `restore()` puts the original method back.
 */
export const deferNextCall = (name: string) => {
  const mock = api as unknown as Record<string, (...args: unknown[]) => unknown>;
  const original = mock[name].bind(api);
  const calls: unknown[][] = [];
  let fire: () => void = () => {};
  const gate = new Promise<void>((resolve) => {
    fire = resolve;
  });
  mock[name] = (...args: unknown[]) => {
    mock[name] = (...rest: unknown[]) => {
      calls.push(rest);
      return original(...rest);
    };
    calls.push(args);
    return gate.then(() => original(...args));
  };
  return {
    calls,
    release: () => fire(),
    restore: () => {
      mock[name] = original;
    },
  };
};

/** A pass-through spy on one mock method: every call's arguments, in order, until `restore()` puts the method back. */
export const countCalls = (name: string) => {
  const mock = api as unknown as Record<string, (...args: unknown[]) => unknown>;
  const original = mock[name];
  const calls: unknown[][] = [];
  mock[name] = (...args: unknown[]) => {
    calls.push(args);
    return original.apply(api, args);
  };
  return {
    calls,
    restore: () => {
      mock[name] = original;
    },
  };
};

/**
 * A pass-through spy on one mock method: every call's arguments and, once the call lands, its answer, in order, until
 * `restore()` puts the method back. A check reads the answer the page itself was handed, which a second call with the
 * same arguments need not repeat.
 */
export const recordedCalls = (name: string) => {
  const mock = api as unknown as Record<string, (...args: unknown[]) => unknown>;
  const original = mock[name];
  const calls: { answer?: unknown; args: unknown[] }[] = [];
  mock[name] = (...args: unknown[]) => {
    const entry: { answer?: unknown; args: unknown[] } = { args };
    calls.push(entry);
    const answer = original.apply(api, args);
    void Promise.resolve(answer).then((value) => (entry.answer = value), () => undefined);
    return answer;
  };
  return {
    calls,
    restore: () => {
      mock[name] = original;
    },
  };
};

// Set once at load so every mount starts signed in; the login checks clear it and put it back themselves.
localStorage.setItem('phoebis.mockSession', 'admin');

export interface Mounted {
  /** Waits until the api's calls have answered and the page has drawn them, whatever the host's load. */
  answered: () => Promise<void>;
  container: HTMLElement;
  /** The memory router's address, so a check reads what a page wrote without a window location. */
  location: () => { hash: string; pathname: string; search: string };
  navigate: (path: string) => Promise<void>;
  settle: (ms?: number) => Promise<void>;
  text: () => string;
  unmount: () => void;
}

const wait = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

// The api's calls still waiting for their answer, the count that `settled` reads. The wrappers stand on the mock's
// prototype, since a check stubs a method as an own property and puts it back with `delete`: a wrapper on the instance
// would leave at the first `delete`, and a stub that saves the method saves the wrapper. A helper of the mock that
// answers a value at once has nothing to wait for and counts nothing. The count falls in `finally`, whose promise
// rejects as the mock's does, so a rejection that a page drops still raises `unhandledRejection`.
let callsInFlight = 0;
const landed = () => {
  callsInFlight -= 1;
};
const methods = Object.getPrototypeOf(api) as object;
for (const name of Object.getOwnPropertyNames(methods)) {
  const method: unknown = Object.getOwnPropertyDescriptor(methods, name)?.value;
  if (name === 'constructor' || typeof method !== 'function') continue;
  Object.defineProperty(methods, name, {
    configurable: true,
    writable: true,
    value(this: unknown, ...args: unknown[]): unknown {
      const answer: unknown = method.apply(this, args);
      if (!(answer instanceof Promise)) return answer;
      callsInFlight += 1;
      return answer.finally(landed);
    },
  });
}

/**
 * A mounted view draws its headings and skeletons at once while the mock answers through `latency` on a real timer, so
 * the signal is the count of the api's calls in flight: two reads of the container's text 50 ms apart that agree, are
 * non-empty and each find that count at zero. One zero read is not enough, since a read can fall between a call's
 * answer and the call the next render makes, while the text still shows the frame before it, such as the session
 * check's splash. The wait is bounded at 5 s, so a mount that draws nothing waits the whole bound and goes on.
 */
async function settled(container: HTMLElement): Promise<void> {
  const started = Date.now();
  let last: string | null = null;
  while (Date.now() - started < 5_000) {
    await wait(50);
    const text = container.textContent ?? '';
    const idle = callsInFlight === 0;
    if (idle && text !== '' && text === last) return;
    last = idle ? text : null;
  }
}

function mounted(container: HTMLElement, root: Root, navigate: Mounted['navigate'], location: Mounted['location']): Mounted {
  return {
    answered: () => settled(container),
    container,
    location,
    navigate,
    settle: (ms = 400) => wait(ms),
    text: () => {
      // Closed <dialog> elements keep their text in the DOM but are not visible, and a description host's node repeats
      // titles no sighted reader sees, so a needle that only a title carries cannot pass on it.
      const clone = container.cloneNode(true) as HTMLElement;
      clone.querySelectorAll('dialog:not([open]), [data-descriptions]').forEach((d) => d.remove());
      return clone.textContent ?? '';
    },
    unmount: () => {
      root.unmount();
      container.remove();
      fake.freeze(null);
    },
  };
}

// The three lazy pages load once before the first mount, so the settle on the in-flight count never waits on a chunk
// fetch the count does not see.
const lazyPages = Promise.all([import('@/pages/AccountsPage'), import('@/pages/AnalyticsPage'), import('@/pages/PoolsPage')]);

/** `now` freezes the clock at that instant before the first render, so only `tick` moves it or fires a timer. */
export async function mount(path: string, options: { now?: number } = {}): Promise<Mounted> {
  await lazyPages;
  if (options.now !== undefined) fake.freeze(options.now);
  const container = document.createElement('div');
  document.body.appendChild(container);
  const root = createRoot(container);
  const router = createMemoryRouter(routes, { initialEntries: [path] });
  root.render(
    <SessionProvider>
      <AppSettingsProvider>
        <RouterProvider router={router} />
      </AppSettingsProvider>
    </SessionProvider>,
  );
  await settled(container);
  return mounted(
    container,
    root,
    async (p) => {
      // A navigation that moves the search alone calls no mock route, so the settle has no call to wait out, and two of
      // its reads could agree on the frame a transition still holds. Written at once, as the pages' own address writes
      // are, the page has drawn the new address by the time the router answers.
      await router.navigate(p, { flushSync: true });
      await settled(container);
    },
    () => {
      const { hash, pathname, search } = router.state.location;
      return { hash, pathname, search };
    },
  );
}

/**
 * Mounts one element under a memory router, for a check over a component the pages do not reach alone. The providers
 * a page has are there too, so a dialog reads the stored expert view as a page's does.
 */
export async function mountNode(node: ReactNode): Promise<Mounted> {
  const container = document.createElement('div');
  document.body.appendChild(container);
  const root = createRoot(container);
  root.render(
    <SessionProvider>
      <AppSettingsProvider>
        <MemoryRouter>{node}</MemoryRouter>
      </AppSettingsProvider>
    </SessionProvider>,
  );
  await settled(container);
  return mounted(
    container,
    root,
    () => {
      throw new Error('a mounted node has no routes to navigate');
    },
    () => {
      throw new Error('a mounted node has no address');
    },
  );
}
