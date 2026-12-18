import type {
  Account,
  AccountCatalog,
  AccountInput,
  AccountRollup,
  AnalyticsGroup,
  AnalyticsQuery,
  AnalyticsSeries,
  ApiKey,
  AttentionItem,
  BurnGroup,
  BurnPoint,
  CapturedBodies,
  CatalogModel,
  CompanionPermission,
  CreatedApiKey,
  DecisionRecord,
  FeatureAccountIds,
  FeatureCallPage,
  FeatureCallQuery,
  FeatureWord,
  KeepaliveOverview,
  KeepaliveRecipe,
  KeyFeatureAccount,
  KeyModels,
  LimitResetsRead,
  MemberBudget,
  ModelRule,
  ModelRulesMode,
  OveragePolicy,
  Overview,
  PairingConfirmed,
  PairingInput,
  PairingPreview,
  PairingSession,
  PairingStart,
  PlacementRow,
  Pool,
  PoolCacheTtl,
  PoolKeepalive,
  PoolPin,
  PoolStrategy,
  QuotaHistory,
  ReconciliationsAnswer,
  RefusalCategoriesAnswer,
  ReplayOutcome,
  RequestDetail,
  RequestPage,
  RequestQuery,
  ResetUse,
  RewritesAnswer,
  RoutingLogPage,
  RoutingLogQuery,
  Session,
  SessionInfo,
  Settings,
  TtlRules,
  UnusedAllowanceAnswer,
} from './types';
import type { Condition, Guardrail, GuardrailCounts, GuardrailMode, GuardrailPreset, GuardrailTestResult } from './types';
import { FAILOVER_PRESETS, SHEDDING_PRESETS } from '@/lib/presets';

/** The account route's cancellation pair. An end travels with the flag, and the flag with an end. */
export type AccountPatch = { canceled: false; subscriptionEndsAt: null } | { canceled: true; subscriptionEndsAt: string };

export interface KeyInput {
  autoModeServer: boolean | null;
  bodyCaptureHours: number | null;
  /** The words that are on, replacing the stored set. */
  companionPermissions: CompanionPermission[];
  enabled: boolean;
  /** An ISO instant, or null for no expiry; undefined leaves the stored expiry alone. */
  expiresAt?: string | null;
  featureAccounts: Record<FeatureWord, KeyFeatureAccount>;
  /** The key's own list in order, replacing it whole. Undefined leaves it alone, and the create route refuses it. */
  guardrails?: string[];
  longContextTwins: boolean;
  modelRules: ModelRule[];
  modelRulesMode: ModelRulesMode;
  name: string;
  notes: string | null;
  poolId: string;
}

export interface CreateKeyInput extends KeyInput {
  guardrails?: never;
}

export type CreateGuardrailInput = GuardrailInput;

export interface CreatePoolInput extends PoolInput {
  guardrails?: never;
}

export type GuardrailPatch = Partial<GuardrailInput> & { preset?: never };

/** The keepalive ceilings a new pool starts with, which the pool dialog shows as its initial values. */
export const KEEPALIVE_DEFAULTS: Omit<PoolKeepalive, 'enabled'> = { maxIdleSeconds: 3_600, maxParkedSeconds: null, scheduledHorizonSeconds: null };

/** Cache TTL policy a new pool starts with: off, so a pool's breakpoints pass through untouched until set. */
export const PLAN_TTL_DEFAULTS: TtlRules = { main: '1h', models: [], subagent: '1h' };
export const METERED_TTL_DEFAULTS: TtlRules = { main: '5m', models: [], subagent: '5m' };
export const CACHE_TTL_DEFAULTS: PoolCacheTtl = { enabled: false, injectWhenAbsent: false, metered: METERED_TTL_DEFAULTS, plan: PLAN_TTL_DEFAULTS };

export type PoolEngineFields = Pick<
  Pool,
  | 'burnAverageSeconds'
  | 'fiveHourCeiling'
  | 'fiveHourShedding'
  | 'inFlightCap'
  | 'migrateWhenSpent'
  | 'overageMoveGraceMinutes'
  | 'protectFableAllowance'
  | 'retryInPlaceSeconds'
  | 'returnToPlan'
  | 'returnToPlanDwellSeconds'
  | 'shedCap'
  | 'shedDwellSeconds'
  | 'slowDown'
  | 'slowDownHoldSeconds'
  | 'slowDownStretchSeconds'
  | 'warmSessions'
  | 'weeklyCeiling'
  | 'windDownMinutes'
>;

/** The store's ceiling, shedding, slow-down, failover and return-to-plan defaults, which a new pool starts with. */
export const POOL_ENGINE_DEFAULTS: PoolEngineFields = {
  ...SHEDDING_PRESETS.balanced,
  ...FAILOVER_PRESETS.balanced,
  fiveHourCeiling: 0.95,
  fiveHourShedding: true,
  migrateWhenSpent: true,
  overageMoveGraceMinutes: 30,
  protectFableAllowance: 'off',
  returnToPlan: 'always',
  returnToPlanDwellSeconds: 900,
  slowDown: false,
  slowDownHoldSeconds: 120,
  slowDownStretchSeconds: 9_000,
  warmSessions: 'when_needed',
  weeklyCeiling: 1,
  windDownMinutes: 30,
};

export type PoolAffinityFields = Pick<Pool, 'affinityMode' | 'minSharedPrefixTokens' | 'sessionPlacement' | 'subagentPlacement'>;

/** The store's pin and placement defaults, which a new pool starts with. */
export const POOL_AFFINITY_DEFAULTS: PoolAffinityFields = {
  affinityMode: 'always',
  minSharedPrefixTokens: 20_000,
  sessionPlacement: 'by_strategy',
  subagentPlacement: 'by_strategy',
};

export interface PoolInput extends PoolEngineFields, PoolAffinityFields {
  affinityTtlSeconds: number;
  autoModeServer: boolean;
  bodyCaptureHours: number;
  cacheDiagnostics: boolean;
  cacheTtl: PoolCacheTtl;
  /** Both words on each save, so None (refused) reaches the stored selection as null. */
  featureAccounts: FeatureAccountIds;
  /** The pool's list in order, replacing it whole. Undefined leaves it alone, and the create route refuses it. */
  guardrails?: string[];
  keepalive: PoolKeepalive;
  /** A member list replaces the pool's whole membership, so a member sent without a budget clears its budget. */
  members: { accountId: string; budgetDailyUsd: number | null; budgetMonthlyUsd: number | null; priority: number }[];
  modelRules: ModelRule[];
  name: string;
  overagePolicy: OveragePolicy;
  /** Order the selection set by account kind before priority; the operator's answer alone. */
  preferSubscription: boolean;
  status: 'active' | 'disabled';
  strategy: PoolStrategy;
  thinkingDiagnostics: boolean;
}

/**
 * A guardrail as the dialog sends it. `pools` and `keys` attach from the guardrail's side: a subject newly named
 * joins the end of its list, one already attached keeps its place, one left out is detached. `preset` applies on a
 * create alone, where the preset supplies the name, the mode and the conditions the input leaves out. `presetVersion`
 * beside `preset` on a create names the version that supplies them and the stamp, and alone on an edit the version
 * that the stamp moves to.
 */
export interface GuardrailInput {
  conditions: Condition[];
  description: string;
  enabled: boolean;
  keys?: string[];
  mode: GuardrailMode;
  name: string;
  pools?: string[];
  preset?: string;
  presetVersion?: number;
}

/** A dry run of a saved guardrail or an unsaved list of conditions over a pool's or a key's captured bodies. */
export interface GuardrailTestInput {
  conditions?: Condition[];
  guardrail?: string;
  keyId?: string;
  /** 1 to 500, the route's 200 when left out. */
  limit?: number;
  poolId?: string;
}

/** The trailing day, or a range the page names. */
export type GuardrailRange = '24h' | Pick<AnalyticsQuery, 'from' | 'to'>;

/** The UTC days the keepalive overview's idle returns sum: the current one and the 6 or 29 before it. */
export type OverviewRange = '7d' | '30d';

export interface Api {
  /** Every budgeted member's spend in its current period; the route reads no range and no filter. */
  analyticsBudgets(): Promise<MemberBudget[]>;
  /**
   * Sends the range, the account, key, model and pool lists and the client and user agent patterns. It sends no probe
   * flag, so the route counts no probe whatever the page's toggle says.
   */
  analyticsPlacements(query: Pick<AnalyticsQuery, 'accountIds' | 'clients' | 'from' | 'keyIds' | 'models' | 'poolIds' | 'to' | 'userAgents'>): Promise<PlacementRow[]>;
  cancelPairing(pairingId: string): Promise<void>;
  clearCooldown(accountId: string, scope: string): Promise<void>;
  clearFunding(accountId: string): Promise<void>;
  completePairing(pairingId: string, input: PairingInput): Promise<PairingPreview>;
  confirmPairing(pairingId: string): Promise<PairingConfirmed>;
  createAccount(input: AccountInput): Promise<Account>;
  createGuardrail(input: CreateGuardrailInput): Promise<Guardrail>;
  createKey(input: CreateKeyInput): Promise<CreatedApiKey>;
  createPool(input: CreatePoolInput): Promise<Pool>;
  /** Removes the account from every pool and deletes it; its request history stays in the ledger. */
  deleteAccount(accountId: string): Promise<void>;
  /** Detaches the guardrail from every pool and key, and the requests it matched keep its id. */
  deleteGuardrail(id: string): Promise<void>;
  deleteKey(id: string): Promise<void>;
  deletePool(id: string): Promise<void>;
  /** Deletes the credential; the account keeps its pool memberships and can be paired again. */
  disconnectAccount(accountId: string): Promise<void>;
  /** `refresh` reads the upstream again before answering rather than the cache. */
  getAccountCatalog(accountId: string, refresh?: boolean): Promise<AccountCatalog>;
  /** `funding` keeps the billed or the plan-funded rows. Under the account grouping a subscription account's row carries its shares. */
  getAnalyticsBreakdown(query: AnalyticsQuery): Promise<AnalyticsGroup[]>;
  /**
   * The route reads the range, the grouping, the Accounts, Keys and Pools filters and the user agent groups, and no
   * other filter of the page narrows it. Naming exactly one account answers that account's shares and unit under any
   * grouping.
   */
  getAnalyticsBurn(range: Pick<AnalyticsQuery, 'from' | 'to'>, groupBy: BurnGroup, filters?: Pick<AnalyticsQuery, 'accountIds' | 'keyIds' | 'poolIds' | 'userAgentGroups'>): Promise<{ bucketSeconds: number; points: BurnPoint[] }>;
  /** Every guardrail's matches over the range, every key's: the route reads no filter. */
  getAnalyticsGuardrails(range: GuardrailRange): Promise<GuardrailCounts>;
  /** The route reads the Accounts filter alone: its windows are the trailing 30 days, whatever the page's range. */
  getAnalyticsReconciliations(filters?: Pick<AnalyticsQuery, 'accountIds'>): Promise<ReconciliationsAnswer>;
  /** The answers the upstream refused in range by category, read off the attempts at the request, the outcome staying succeeded. */
  getAnalyticsRefusalCategories(query: AnalyticsQuery): Promise<RefusalCategoriesAnswer>;
  /**
   * The moves and the rewrite tokens keep the named accounts' rows, and the held time the named accounts' and pools'.
   */
  getAnalyticsRewrites(range: Pick<AnalyticsQuery, 'from' | 'to'>, filters?: Pick<AnalyticsQuery, 'accountIds' | 'poolIds'>): Promise<RewritesAnswer>;
  /** `funding` keeps the billed or the plan-funded rows. Under the account grouping each point's subscription groups carry their shares. */
  getAnalyticsSeries(query: AnalyticsQuery): Promise<AnalyticsSeries>;
  /** The weekly resets of the span per subscription account, the Accounts filter alone narrowing it. */
  getAnalyticsUnusedAllowance(span: Pick<AnalyticsQuery, 'from' | 'to'>, filters?: Pick<AnalyticsQuery, 'accountIds'>): Promise<UnusedAllowanceAnswer>;
  /** The conditions that hold now, worst first and the oldest first within a kind: the route's order is the ranking. */
  getAttention(): Promise<AttentionItem[]>;
  getCapturedBodies(requestId: string): Promise<CapturedBodies | null>;
  /** Null for a decision the ledger no longer holds. */
  getDecision(requestId: string, seq: number): Promise<DecisionRecord | null>;
  getGuardrail(id: string): Promise<Guardrail>;
  getKeepaliveOverview(q?: { range?: OverviewRange }): Promise<KeepaliveOverview>;
  getKeyModels(keyId: string): Promise<KeyModels>;
  getOverview(): Promise<Overview>;
  getQuotaHistory(accountId: string): Promise<QuotaHistory[]>;
  /** Null for a request the ledger no longer holds. */
  getRequest(id: string): Promise<RequestDetail | null>;
  /** Null when no session cookie is valid, which is what puts the login screen up. */
  getSession(): Promise<SessionInfo | null>;
  getSettings(): Promise<Settings>;
  listAccountRollups(from: string, to: string): Promise<AccountRollup[]>;
  listAccounts(): Promise<Account[]>;
  listCatalog(): Promise<CatalogModel[]>;
  /** The union by id of the named accounts' live catalogs; a failed fetch contributes nothing. */
  listCatalogOf(accountIds: string[]): Promise<CatalogModel[]>;
  listFeatureCalls(query?: FeatureCallQuery): Promise<FeatureCallPage>;
  /** The presets this build ships, each at its current version. */
  listGuardrailPresets(): Promise<GuardrailPreset[]>;
  listGuardrails(): Promise<Guardrail[]>;
  listKeepaliveRecipes(): Promise<KeepaliveRecipe[]>;
  listKeys(): Promise<ApiKey[]>;
  /** `GET /admin/pools/{id}/pins`: each pin under the pool's keys, the ones the Sessions list hides among them. */
  listPoolPins(poolId: string): Promise<PoolPin[]>;
  listPools(): Promise<Pool[]>;
  listRequests(query?: RequestQuery): Promise<RequestPage>;
  listRoutingLog(query?: RoutingLogQuery): Promise<RoutingLogPage>;
  listSessions(): Promise<Session[]>;
  login(secret: string, stayLoggedIn?: boolean): Promise<SessionInfo>;
  logout(): Promise<void>;
  pauseAccount(accountId: string): Promise<void>;
  /** `POST /admin/accounts/{id}/limit-resets/read`, quiet for the shell's toast: the dialog draws its failure. */
  readLimitResets(accountId: string): Promise<LimitResetsRead>;
  refreshUsage(accountId: string): Promise<void>;
  /** `revision` is the one the row was read at; a save over a row that moved since answers 409 `stale_edit`. */
  renameAccount(accountId: string, label: string, revision?: number): Promise<Account>;
  /** `POST /admin/ledger/parked/replay`; a `503` under a held writer is thrown as an `ApiError` the caller draws. */
  replayParked(): Promise<ReplayOutcome>;
  resumeAccount(accountId: string): Promise<void>;
  revokeKey(id: string): Promise<void>;
  rotateKey(id: string): Promise<CreatedApiKey>;
  startPairing(start: PairingStart): Promise<PairingSession>;
  testGuardrail(input: GuardrailTestInput): Promise<GuardrailTestResult>;
  /** `revision` is the one the row was read at; a save over a row that moved since answers 409 `stale_edit`. */
  updateAccount(accountId: string, patch: AccountPatch, revision?: number): Promise<Account>;
  /** Sends the members `input` defines. `revision` is the one the row was read at, as on the other edits. */
  updateGuardrail(id: string, input: GuardrailPatch, revision?: number): Promise<Guardrail>;
  /** `revision` is the one the row was read at. A save over a row that moved since answers 409 `stale_edit`. */
  updateKey(id: string, input: KeyInput, revision?: number): Promise<ApiKey>;
  updatePool(id: string, input: PoolInput, revision?: number): Promise<Pool>;
  /**
   * `POST /admin/accounts/{id}/limit-resets/{grant}/use`, quiet too. A refusal is thrown as an `ApiError` with its
   * code. `revision` is the one of the `limitResets` member the use was confirmed on, and a member the account no
   * longer carries answers 409 `limit_reset_account_changed`.
   */
  useLimitReset(accountId: string, grantId: string, revision?: number): Promise<ResetUse>;
  verifyAccount(accountId: string): Promise<{ ok: boolean; status: number }>;
}
