import type { AccountPatch, Api, CreateKeyInput, CreatePoolInput, KeyInput, PoolInput } from './client';
import type { GuardrailInput, GuardrailPatch, GuardrailRange, GuardrailTestInput, OverviewRange } from './client';
import * as d from './decode';
import type { Account, AccountCatalog, AccountInput, AnalyticsGroup, AnalyticsGroupBy, AnalyticsQuery, AnalyticsSeries, ApiKey, BurnGroup, CatalogModel, CreatedApiKey, FeatureCallQuery, PairingConfirmed, PairingInput, PairingPreview, PairingStart, RequestDetail, RequestQuery, RoutingLogQuery, SessionInfo } from './types';
import { clock } from '@/lib/clock';
import { messageOf } from '@/lib/format';

export class ApiError extends Error {
  code: string | null;
  /** The route the failed call read, so a read of it that later succeeds can clear the failure notice it raised. */
  path: string | null;
  status: number;
  constructor(status: number, message: string, code: string | null, path: string | null = null) {
    super(message);
    this.code = code;
    this.path = path;
    this.status = status;
  }
}

/** A call refused because the session has ended. The 401 of `login` itself means a secret that does not match. */
export const isUnauthorized = (e: unknown): e is ApiError => e instanceof ApiError && e.status === 401;

/** A write refused because the row moved since the dialog read it, which the dialog answers with Reload. */
export const isStaleEdit = (e: unknown): e is ApiError => e instanceof ApiError && e.status === 409 && e.code === 'stale_edit';

/** The router took the secret, yet the session read that follows finds no session: the browser dropped the cookie. */
export class SessionNotKept extends Error {
  constructor() {
    super('the router accepted the secret but the browser kept no session cookie');
  }
}

/** What a failed call reports: the route it was, and the server's own message where there was one. */
export interface Failure {
  message: string | null;
  path: string;
  /** 0 when the router never answered, so a caller can word a transport error differently. */
  status: number;
}

/** The message of a call that got no answer. It stands in for the browser's own text, which differs by browser. */
export const NO_ANSWER = 'the router did not answer';

interface Hooks {
  onFailure: (failure: Failure) => void;
  onForbidden: (message: string) => void;
  onRecovered: (path: string) => void;
  onUnauthorized: () => void;
}
let hooks: Hooks = { onFailure: () => undefined, onForbidden: () => undefined, onRecovered: () => undefined, onUnauthorized: () => undefined };
/**
 * The session provider installs these once; a 401 anywhere returns the app to the login, a 403 names the
 * refusal, and everything else reaches the shell's toast from here rather than from each page.
 */
export const setHooks = (next: Hooks) => {
  hooks = next;
};

let buildHook: ((router: string) => void) | null = null;
let buildNoted = false;

/**
 * The build the router named on an answer, compared with the bundle's own. The registered hook fires once on a
 * difference.
 */
export function noteBuild(build: string | null): void {
  // A side that cannot name its build never differs, so a local build without a tree and an older router never nag.
  if (build === null || build === 'unknown' || __PHOEBIS_BUILD__ === 'unknown' || build === __PHOEBIS_BUILD__) return;
  if (buildHook === null || buildNoted) return;
  buildNoted = true;
  buildHook(build);
}

/**
 * The shell's build hook, apart from setHooks, whose call replaces the provider's handlers. A registration arms the
 * hook again, and an answer that lands with none registered (the login's, before the shell mounts) notes nothing,
 * since the next answer carries the header too.
 */
export function setBuildHook(hook: ((router: string) => void) | null): void {
  buildHook = hook;
  buildNoted = false;
}

/** What a call reads as it starts, from the synchronous window open then: whether its failure goes unreported, and the
 *  caller's signal of a read. */
export interface CallContext {
  quiet: boolean;
  signal: AbortSignal | null;
}

let ambient: CallContext = { quiet: false, signal: null };

/** The context open now, which a loader captures ahead of an await and re-opens whole behind it with `within`. */
export const currentContext = (): CallContext => ambient;

/** Runs `fn` with `context` as the context of each call it starts. The window is synchronous: it closes before `fn`'s
 *  promise settles, so only the calls started inside it read it. */
export function within<T>(context: CallContext, fn: () => T): T {
  const was = ambient;
  ambient = context;
  try {
    return fn();
  } finally {
    ambient = was;
  }
}

/**
 * Runs `fn` with the failure reports of the calls it starts dropped, so a refresh that continues a failing streak does
 * not toast the failure the streak's first read already reported.
 */
export const quietly = <T>(fn: () => T): T => within({ ...ambient, quiet: true }, fn);

/**
 * Runs `fn` with `signal` as the caller's signal of each read it starts, so a hook ends the reads of a run that a
 * newer one replaced. A write started inside it takes no signal. A caller that captured no signal hands null, and the
 * reads inside then take none.
 */
export const abortable = <T>(signal: AbortSignal | null, fn: () => T): T => within({ ...ambient, signal }, fn);

/**
 * The sessions that ended or started so far: the router's 204 to a logout, an accepted login and a 401 that ends the
 * session raise it. A call notes it as it starts, so its 401 ends the session that sent it alone, and the 401 of a call
 * sent between two sessions ends neither. A failed logout leaves it, so the 401 of a call that the logout overtook
 * still ends the kept session.
 */
let sessionsEnded = 0;

/** `HttpApi.logout` calls it at the router's 204 alone, and `HttpApi.login` once the router accepts its `POST`, so the
 *  calls of the session that the login starts note a count of their own. */
function sessionEnded(): void {
  sessionsEnded += 1;
}

/** The one place a failed call is reported from. */
const reportFailure = (failure: Failure) => {
  if (!ambient.quiet) hooks.onFailure(failure);
};

/** A read of `path` answered after its failing streak, so the failure notice the streak raised is out of date. */
export const reportRecovery = (path: string) => {
  hooks.onRecovered(path);
};

/**
 * How long a read waits for its whole answer, head and body, before it fails as a router that never answered. Far
 * above the slowest honest admin read (a seven-day custom range on the statistics routes answers in seconds), so an
 * honest read never meets it, and a stalled one frees its hook's next tick within a minute.
 */
const READ_DEADLINE_MS = 60_000;

/**
 * Runs `read` with a signal that aborts it once `READ_DEADLINE_MS` has passed or `caller` aborts, whichever comes
 * first, and fails a read the deadline cut short with the deadline's own words. Everything `read` waits on, the body
 * included, counts, so a router that sends the head and stalls the body fails the read the same way.
 */
async function withinDeadline<T>(read: (signal: AbortSignal) => Promise<T>, caller: AbortSignal | null): Promise<T> {
  const controller = new AbortController();
  const timer = clock.setTimeout(() => controller.abort(), READ_DEADLINE_MS);
  const supersede = () => controller.abort();
  if (caller?.aborted) supersede();
  else caller?.addEventListener('abort', supersede);
  try {
    return await read(controller.signal);
  } catch (e) {
    if (caller?.aborted) throw new Error('superseded by a newer read', { cause: e });
    throw controller.signal.aborted ? new Error(`no answer within ${READ_DEADLINE_MS / 1_000} s`) : e;
  } finally {
    clock.clearTimeout(timer);
    // A run under auto reload hands each of its refreshes the same signal, so a listener left behind would add up.
    caller?.removeEventListener('abort', supersede);
  }
}

/**
 * `report` names the failure hooks a call runs, `'all'` by default. `'quiet'` keeps a failure from the shell's toast
 * for a read that draws its own failed state and repeats on a schedule, which would otherwise toast once per tick, and
 * a 401 still returns the console to the login. `'none'` runs none of the failure hooks, the 401's included, for the
 * callers that report their own refusals: the login, which draws each refusal of its own call, since a toast would
 * stand under the login or wait for a shell that is not mounted, and the logout, whose refusal the session provider
 * toasts over the kept view.
 */
export async function call<T = unknown>(method: string, path: string, body?: unknown, { report = 'all' }: { report?: 'all' | 'none' | 'quiet' } = {}): Promise<T> {
  // Read before the first await: the context's window is synchronous, and the report comes after the answer.
  const context = ambient;
  const silent = report !== 'all' || context.quiet;
  const caller = method === 'GET' ? context.signal : null;
  const session = sessionsEnded;
  const answer = async (signal?: AbortSignal) => {
    const response = await fetch(path, { body: body === undefined ? undefined : JSON.stringify(body), credentials: 'same-origin', headers: body === undefined ? {} : { 'content-type': 'application/json' }, method, signal });
    // Every answer names the router's build, a refusal's and an empty one's among them.
    noteBuild(response.headers.get('x-phoebis-build'));
    return { response, text: response.status === 204 ? '' : await response.text() };
  };
  let response: Response;
  let text: string;
  try {
    // A write gets no deadline: one the router landed after the console gave up would read as failed, and the page
    // would offer to retry a write that already happened.
    ({ response, text } = await (method === 'GET' ? withinDeadline(answer, caller) : answer()));
  } catch (e) {
    // A router that never answered, or not within the deadline: the page below draws its error state, and the hook
    // says which route. A superseded read reports nothing, since the newer read answers the page.
    const message = e instanceof TypeError ? NO_ANSWER : messageOf(e);
    if (!silent && !caller?.aborted) reportFailure({ message, path, status: 0 });
    throw new ApiError(0, message, null, path);
  }
  if (response.status === 204) return undefined as T;
  let parsed: unknown = null;
  try {
    if (text) parsed = JSON.parse(text);
  } catch {
    if (response.ok) {
      // A front ahead of the router can answer 2xx with a page of its own. That is no answer of the router, so it fails
      // as one that never answered, with status 0, and the login's outage card, which draws the status, meets no 2xx.
      // The notice draws the route beside the report's message, and a page draws the error's message on its own.
      const answered = `answered ${response.status} with a body that is no JSON`;
      if (!silent) reportFailure({ message: answered, path, status: 0 });
      throw new ApiError(0, `${method} ${path} ${answered}`, null, path);
    }
  }
  if (!response.ok) {
    const answered = parsed && typeof parsed === 'object' && typeof (parsed as { error?: unknown }).error === 'string' ? (parsed as { error: string }).error : null;
    const message = answered ?? `${method} ${path} answered ${response.status}`;
    if (report !== 'none') {
      if (response.status === 401) {
        // The 401 ends the session it answers, so a later 401 of the same session, landing behind the next login,
        // ends nothing.
        if (session === sessionsEnded) {
          sessionsEnded += 1;
          hooks.onUnauthorized();
        }
      } else if (response.status === 403 && !silent) hooks.onForbidden(message);
      // A 404 is how the routes answer for a request or a body the router never kept, which the page reading
      // it draws as a state of its own; everything else is a failure the operator has to be told about.
      else if (response.status !== 404 && !silent) reportFailure({ message: answered, path, status: response.status });
    }
    throw new ApiError(response.status, message, response.headers.get('x-phoebis-error-code'), path);
  }
  return parsed as T;
}

/** A refusal with `status` reads as null. A decoder that throws still rethrows, since its error is no `ApiError`. */
const unlessStatus = async <T,>(status: number, read: Promise<T>): Promise<T | null> => {
  try {
    return await read;
  } catch (e) {
    if (e instanceof ApiError && e.status === status) return null;
    throw e;
  }
};

/** A 404 is a row the ledger no longer holds, read as gone. */
const unlessGone = <T,>(read: Promise<T>) => unlessStatus(404, read);

const qs = (params: Record<string, string | number | boolean | string[] | undefined>) => {
  const q = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) {
    if (v === undefined || (Array.isArray(v) && v.length === 0)) continue;
    q.set(k, Array.isArray(v) ? v.join(',') : String(v));
  }
  const s = q.toString();
  return s ? `?${s}` : '';
};
const range = (from: string, to: string) => `${Date.parse(from)},${Date.parse(to)}`;
// `qs` joins a list with commas, which a pattern may hold, so a pattern list travels joined by newline, and an empty
// one is left out as `qs` leaves out an empty list.
const lines = (v?: string[]) => (v?.length ? v.join('\n') : undefined);
const analytics = (q: Omit<Partial<AnalyticsQuery>, 'groupBy'> & { groupBy?: AnalyticsGroupBy | BurnGroup }) =>
  qs({ accounts: q.accountIds, clients: lines(q.clients), funding: q.funding, group_by: q.groupBy, include_probes: q.includeProbes, keys: q.keyIds, kinds: q.kinds, models: q.models, pools: q.poolIds, range: q.from !== undefined && q.to !== undefined ? range(q.from, q.to) : undefined, user_agent_groups: lines(q.userAgentGroups), user_agents: lines(q.userAgents) });

/** Each model once, the first catalog naming an id answering for it, in id order; a fetch that failed adds nothing. */
export const catalogUnion = (catalogs: (AccountCatalog | null)[]): CatalogModel[] => {
  const out = new Map<string, CatalogModel>();
  for (const c of catalogs) for (const m of c?.models ?? []) if (!out.has(m.id)) out.set(m.id, m);
  return [...out.values()].sort((x, y) => x.id.localeCompare(y.id));
};

// The fence is a number the decoder read, so there is nothing to parse and nothing to refuse.
const withRevision = (body: Record<string, unknown>, revision?: number) =>
  revision === undefined ? body : { ...body, expected_revision: revision };

// The writes of the pool, key and account dialogs, the pairing dialog's start, the account's two inline editors and
// the reset dialog's read and use: each shows a refusal in its own callout or footer, so the shell's toast would only
// repeat it.
const DIALOG_WRITE = { report: 'quiet' } as const;

export class HttpApi implements Api {
  analyticsBudgets = async () => (await call<{ members: unknown[] }>('GET', '/admin/analytics/budgets')).members.map(d.decodeMemberBudget);
  analyticsPlacements = async (q: Pick<AnalyticsQuery, 'accountIds' | 'clients' | 'from' | 'keyIds' | 'models' | 'poolIds' | 'to' | 'userAgents'>) =>
    (await call<{ rows: unknown[] }>('GET', `/admin/analytics/placements${analytics({ accountIds: q.accountIds, clients: q.clients, from: q.from, keyIds: q.keyIds, models: q.models, poolIds: q.poolIds, to: q.to, userAgents: q.userAgents })}`)).rows.map(d.decodePlacementRow);
  cancelPairing = (pairingId: string) => call<void>('DELETE', `/admin/oauth/sessions/${enc(pairingId)}`);
  clearCooldown = (accountId: string, scope: string) => call<void>('DELETE', `/admin/accounts/${enc(accountId)}/cooldowns/${enc(scope)}`);
  clearFunding = (accountId: string) => call<void>('POST', `/admin/accounts/${enc(accountId)}/clear-funding`);
  completePairing = async (pairingId: string, input: PairingInput): Promise<PairingPreview> => {
    const r = await call<{ pending: { email: string; organization_name: string | null } }>('POST', `/admin/oauth/sessions/${enc(pairingId)}/callback`, input);
    return { email: r.pending.email, organization: r.pending.organization_name ?? 'Personal', state: pairingId };
  };
  confirmPairing = async (pairingId: string): Promise<PairingConfirmed> => d.decodePairingConfirmed(await call('POST', `/admin/oauth/sessions/${enc(pairingId)}/confirm`));
  createAccount = async (input: AccountInput): Promise<Account> => d.decodeAccount(await call('POST', '/admin/accounts', { id: input.id, kind: input.kind, label: input.label, secret: input.secret }, DIALOG_WRITE));
  createGuardrail = async (input: GuardrailInput) => d.decodeGuardrail(await call('POST', '/admin/guardrails', { ...d.encodeGuardrail(input), id: slug(input.name) }, DIALOG_WRITE));
  createKey = async (input: CreateKeyInput): Promise<CreatedApiKey> => d.decodeCreatedKey(await call('POST', '/admin/keys', { ...d.encodeKey(input), id: slug(input.name) }, DIALOG_WRITE));
  createPool = async (input: CreatePoolInput) => d.decodePool(await call('POST', '/admin/pools', { ...d.encodePool(input), id: slug(input.name) }, DIALOG_WRITE));
  deleteAccount = (accountId: string) => call<void>('DELETE', `/admin/accounts/${enc(accountId)}`);
  deleteGuardrail = (id: string) => call<void>('DELETE', `/admin/guardrails/${enc(id)}`);
  deleteKey = (id: string) => call<void>('DELETE', `/admin/keys/${enc(id)}`);
  deletePool = (id: string) => call<void>('DELETE', `/admin/pools/${enc(id)}`);
  disconnectAccount = (accountId: string) => call<void>('DELETE', `/admin/accounts/${enc(accountId)}/credentials`);
  getAccountCatalog = async (accountId: string, refresh?: boolean) => d.decodeAccountCatalog(await call('GET', `/admin/accounts/${enc(accountId)}/catalog${qs({ refresh: refresh ? 1 : undefined })}`));
  getAnalyticsBreakdown = async (q: AnalyticsQuery): Promise<AnalyticsGroup[]> => (await call<{ rows: unknown[] }>('GET', `/admin/analytics/breakdown${analytics(q)}`)).rows.map(d.decodeAnalyticsGroup);
  getAnalyticsBurn = async (r: Pick<AnalyticsQuery, 'from' | 'to'>, groupBy: BurnGroup, filters: Pick<AnalyticsQuery, 'accountIds' | 'keyIds' | 'poolIds' | 'userAgentGroups'> = {}) =>
    d.decodeBurn(await call('GET', `/admin/analytics/burn${analytics({ accountIds: filters.accountIds, from: r.from, groupBy, keyIds: filters.keyIds, poolIds: filters.poolIds, to: r.to, userAgentGroups: filters.userAgentGroups })}`));
  getAnalyticsGuardrails = async (r: GuardrailRange) => d.decodeGuardrailCounts(await call('GET', `/admin/analytics/guardrails${qs({ range: r === '24h' ? r : range(r.from, r.to) })}`));
  getAnalyticsReconciliations = async (filters: Pick<AnalyticsQuery, 'accountIds'> = {}) => d.decodeReconciliations(await call('GET', `/admin/analytics/reconciliations${analytics({ accountIds: filters.accountIds })}`));
  getAnalyticsRefusalCategories = async (query: AnalyticsQuery) => d.decodeRefusalCategories(await call('GET', `/admin/analytics/refusal_categories${analytics(query)}`));
  getAnalyticsRewrites = async (r: Pick<AnalyticsQuery, 'from' | 'to'>, filters: Pick<AnalyticsQuery, 'accountIds' | 'poolIds'> = {}) =>
    d.decodeRewrites(await call('GET', `/admin/analytics/rewrites${analytics({ accountIds: filters.accountIds, from: r.from, poolIds: filters.poolIds, to: r.to })}`));
  getAnalyticsSeries = async (q: AnalyticsQuery): Promise<AnalyticsSeries> => d.decodeAnalyticsSeries(await call('GET', `/admin/analytics/series${analytics(q)}`));
  getAnalyticsUnusedAllowance = async (span: Pick<AnalyticsQuery, 'from' | 'to'>, filters: Pick<AnalyticsQuery, 'accountIds'> = {}) =>
    d.decodeUnusedAllowance(await call('GET', `/admin/analytics/unused_allowance${analytics({ accountIds: filters.accountIds, from: span.from, to: span.to })}`));
  getAttention = async () => (await call<{ items: unknown[] }>('GET', '/admin/attention', undefined, { report: 'quiet' })).items.map(d.decodeAttention);
  getCapturedBodies = (requestId: string) => unlessGone(call('GET', `/admin/requests/${enc(requestId)}/bodies`).then(d.decodeBodies));
  getDecision = (requestId: string, seq: number) => unlessGone(call('GET', `/admin/requests/${enc(requestId)}/decisions/${seq}`).then(d.decodeDecisionRecord));
  getGuardrail = async (id: string) => d.decodeGuardrail(await call('GET', `/admin/guardrails/${enc(id)}`));
  getKeepaliveOverview = async (q?: { range?: OverviewRange }) => d.decodeKeepaliveOverview(await call('GET', `/admin/keepalive/overview${qs({ range: q?.range })}`));
  getKeyModels = async (keyId: string) => d.decodeKeyModels(await call('GET', `/admin/keys/${enc(keyId)}/models`));
  getOverview = async () => d.decodeDashboard(await call('GET', '/admin/dashboard'));
  getQuotaHistory = async (accountId: string) => d.decodeQuotaHistory(await call('GET', `/admin/accounts/${enc(accountId)}/quota?range=7d`));
  getRequest = (id: string): Promise<RequestDetail | null> =>
    unlessGone(
      call<{ events: unknown[]; request: unknown; stream_cut?: unknown }>('GET', `/admin/requests/${enc(id)}`).then((body) => ({
        events: body.events.map(d.decodeRequestEvent),
        request: d.decodeRequest(body.request),
        streamCut: d.decodeStreamCut(body.stream_cut),
      })),
    );
  // No hook runs: a missing session is the normal first load, not a lost one for the hook to report.
  getSession = (): Promise<SessionInfo | null> => unlessStatus(401, call('GET', '/admin/session', undefined, { report: 'none' }).then(d.decodeSessionInfo));
  getSettings = async () => d.decodeSettings(await call('GET', '/admin/settings'));
  listAccountRollups = async (from: string, to: string) => d.decodeAccountRollups(await call('GET', `/admin/analytics/accounts?range=${range(from, to)}`));
  listAccounts = async () => (await call<{ accounts: unknown[] }>('GET', '/admin/accounts')).accounts.map(d.decodeAccount);
  listCatalog = async (): Promise<CatalogModel[]> => {
    // The caller's context closes at the await, so the catalog reads behind it re-open the one captured ahead of it.
    const context = currentContext();
    // The decoded status folds a disconnected account into 'unpaired' along with one never paired; both are
    // the accounts a catalog fetch has nothing to ask.
    const accounts = (await this.listAccounts()).filter((a) => a.status !== 'unpaired');
    return within(context, () => this.listCatalogOf(accounts.map((a) => a.id)));
  };
  listCatalogOf = async (accountIds: string[]): Promise<CatalogModel[]> => catalogUnion(await Promise.all(accountIds.map((id) => this.getAccountCatalog(id).catch(() => null))));
  listFeatureCalls = async (q: FeatureCallQuery = {}) =>
    d.decodeFeatureCallPage(await call('GET', `/admin/feature-calls${qs({ accounts: q.accounts, cursor: q.cursor, features: q.features, from: q.from, keys: q.keys, outcomes: q.outcomes, to: q.to })}`));
  listGuardrailPresets = async () => (await call<{ presets: unknown[] }>('GET', '/admin/guardrails/presets')).presets.map(d.decodeGuardrailPreset);
  listGuardrails = async () => (await call<{ guardrails: unknown[] }>('GET', '/admin/guardrails')).guardrails.map(d.decodeGuardrail);
  listKeepaliveRecipes = async () => (await call<{ recipes: unknown[] }>('GET', '/admin/keepalive/recipes')).recipes.map(d.decodeRecipe);
  listKeys = async () => (await call<{ keys: unknown[] }>('GET', '/admin/keys')).keys.map(d.decodeKey);
  listPools = async () => (await call<{ pools: unknown[] }>('GET', '/admin/pools')).pools.map(d.decodePool);
  listRequests = async (q: RequestQuery = {}) =>
    d.decodeRequestPage(
      await call('GET', `/admin/requests${qs({ accounts: q.accountIds, agent_id: q.agentId, agent_types: q.agentTypes, cache_miss_reasons: q.cacheMissReasons, classifiers: q.classifiers, client: q.client, cursor: q.cursor, dir: q.dir, efforts: q.efforts, fallback: q.fallback, fixed_end: q.fixedEnd, from: q.from ? Date.parse(q.from) : undefined, guardrails: q.guardrails, held: q.held, include_probes: q.includeProbes, input_transformations: q.inputTransformations, keys: q.keyIds, kinds: q.kind ? [q.kind] : undefined, landed_after: q.landedAfter, limit: q.limit, models: q.models, order: q.order, outcomes: q.outcomes, pools: q.poolIds, refusal_categories: q.refusalCategories, request: q.request, request_classes: q.requestClasses, session: q.session, speeds: q.speeds, statuses: q.statuses?.map(String), stop_reasons: q.stopReasons, text: q.search, to: q.to ? Date.parse(q.to) : undefined, turn_origins: q.turnOrigins, user_agent: q.userAgent })}`),
    );
  // The route reads RFC 3339 instants, so the two times pass through as the page wrote them.
  listRoutingLog = async (q: RoutingLogQuery = {}) =>
    d.decodeRoutingLogPage(await call('GET', `/admin/routing-log${qs({ accounts: q.accountIds, agent_id: q.agentId, cursor: q.cursor, dir: q.dir, from: q.from, keys: q.keyIds, kinds: q.kinds, limit: q.limit, models: q.models, pools: q.poolIds, request: q.request, session: q.session, to: q.to })}`));
  listSessions = async () => (await call<{ sessions: unknown[] }>('GET', '/admin/sessions')).sessions.map(d.decodeSession);
  login = async (secret: string, stayLoggedIn?: boolean): Promise<SessionInfo> => {
    await call<void>('POST', '/admin/session', { secret, stay_logged_in: stayLoggedIn === true }, { report: 'none' });
    sessionEnded();
    const me = await this.getSession();
    if (!me) throw new SessionNotKept();
    return me;
  };
  logout = async (): Promise<void> => {
    const answered = await call<unknown>('DELETE', '/admin/session', undefined, { report: 'none' });
    if (answered !== undefined) throw new ApiError(0, 'DELETE /admin/session did not answer 204', null, '/admin/session');
    sessionEnded();
  };
  pauseAccount = (accountId: string) => call<void>('POST', `/admin/accounts/${enc(accountId)}/pause`);
  readLimitResets = async (accountId: string) => d.decodeLimitResetsRead(await call('POST', `/admin/accounts/${enc(accountId)}/limit-resets/read`, undefined, DIALOG_WRITE));
  refreshUsage = async (accountId: string) => {
    await call('POST', `/admin/accounts/${enc(accountId)}/usage/refresh`);
  };
  renameAccount = async (accountId: string, label: string, revision?: number) =>
    d.decodeAccount(await call('PATCH', `/admin/accounts/${enc(accountId)}`, withRevision({ label }, revision), DIALOG_WRITE));
  // Quiet: the dashboard's line draws a refusal, the held writer's `503` among them, in its own slot.
  replayParked = async () => d.decodeReplay(await call('POST', '/admin/ledger/parked/replay', undefined, { report: 'quiet' }));
  resumeAccount = (accountId: string) => call<void>('POST', `/admin/accounts/${enc(accountId)}/resume`);
  revokeKey = (id: string) => call<void>('POST', `/admin/keys/${enc(id)}/revoke`);
  rotateKey = async (id: string): Promise<CreatedApiKey> => d.decodeCreatedKey(await call('POST', `/admin/keys/${enc(id)}/rotate`));
  startPairing = async (start: PairingStart) =>
    d.decodePairingSession(await call('POST', '/admin/oauth/sessions', 'accountId' in start ? { account_id: start.accountId, login: 'claude_ai' } : { login: 'claude_ai', new: { id: start.id, label: start.label } }, DIALOG_WRITE));
  // The test panel draws a refusal in its own slot.
  testGuardrail = async (input: GuardrailTestInput) => d.decodeGuardrailTest(await call('POST', '/admin/guardrails/test', d.encodeGuardrailTest(input), DIALOG_WRITE));
  updateAccount = async (accountId: string, patch: AccountPatch, revision?: number) =>
    d.decodeAccount(
      await call('PATCH', `/admin/accounts/${enc(accountId)}`, withRevision(d.encodeAccountPatch(patch), revision), DIALOG_WRITE),
    );
  updateGuardrail = async (id: string, input: GuardrailPatch, revision?: number) => d.decodeGuardrail(await call('PATCH', `/admin/guardrails/${enc(id)}`, withRevision(d.encodeGuardrail(input), revision), DIALOG_WRITE));
  updateKey = async (id: string, input: KeyInput, revision?: number): Promise<ApiKey> => d.decodeKey(await call('PATCH', `/admin/keys/${enc(id)}`, withRevision(d.encodeKey(input), revision), DIALOG_WRITE));
  // The route writes the settings and the members in one transaction, so a refusal stores nothing; a 409
  // `stale_edit` means the row moved since the dialog read it, which the dialog answers with Reload.
  updatePool = async (id: string, input: PoolInput, revision?: number) => d.decodePool(await call('PATCH', `/admin/pools/${enc(id)}`, withRevision(d.encodePool(input), revision), DIALOG_WRITE));
  useLimitReset = async (accountId: string, grantId: string, revision?: number) =>
    d.decodeResetUse(await call('POST', `/admin/accounts/${enc(accountId)}/limit-resets/${enc(grantId)}/use`, revision === undefined ? undefined : withRevision({}, revision), DIALOG_WRITE));
  verifyAccount = async (accountId: string) => d.decodeVerification(await call('POST', `/admin/accounts/${enc(accountId)}/verify`));
}

const enc = encodeURIComponent;
/** The API wants a slug id; the dialogs ask for a name, so the id is derived the way the mock derived pool ids. */
export const slug = (name: string) =>
  name
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .slice(0, 64)
    .replace(/^-+|-+$/g, '') || 'item';
