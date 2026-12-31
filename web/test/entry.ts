import { installMockClock } from '@/mock';

export * from '@/api/decode';
export * from '@/api/fold';
export * from '@/api/http';
export {
  ACCOUNT_KIND_VALUES,
  ATTEMPT_OUTCOME_VALUES,
  ATTENTION_KIND_VALUES,
  ATTENTION_PAGE_VALUES,
  ATTENTION_SUBJECT_VALUES,
  BUDGET_PERIOD_VALUES,
  CONDITION_OPERATOR_VALUES,
  CONDITION_SUBJECT_VALUES,
  ELIGIBILITY_VALUES,
  GUARDRAIL_MODE_VALUES,
  LIFECYCLE_VALUES,
  MESSAGE_SELECTOR_VALUES,
  OVERAGE_POLICY_VALUES,
  PARK_KIND_VALUES,
  PLACEMENT_RUNG_VALUES,
  PLAN_WORDS,
  POOL_STATUS_VALUES,
  POOL_STRATEGY_VALUES,
  RECIPE_CAUSE_VALUES,
  RECIPE_STATE_VALUES,
  REQUEST_KIND_VALUES,
  REQUEST_OUTCOME_VALUES,
  TEST_VERDICT_VALUES,
} from '@/api/types';
export { COUNT_AXIS, accountColor, accountSlots } from '@/components/charts/theme';
export * from '@/lib/accountUses';
export * from '@/lib/address';
export * from '@/lib/allowance';
export * from '@/lib/analytics';
export * from '@/lib/analyticsControls';
export * from '@/lib/attention';
export * from '@/lib/autoMode';
export * from '@/lib/bodies';
export * from '@/lib/buckets';
export * from '@/lib/cache';
export * from '@/lib/capture';
export * from '@/lib/chunks';
export * from '@/lib/client';
export { installClock } from '@/lib/clock';
export * from '@/lib/costs';
export * from '@/lib/decisionStrip';
export * from '@/lib/dimensions';
export * from '@/lib/filterBar';
export * from '@/lib/follow';
export * from '@/lib/format';
export * from '@/lib/forms';
export * from '@/lib/guardrails';
export * from '@/lib/inputTransformations';
export * from '@/lib/keepalive';
// keepalive and quota both export a STATUS_TONE, which the two star exports would drop: quota's keeps the name through
// the explicit export below, and keepalive's reads under this alias.
export { STATUS_TONE as LIFECYCLE_STATUS_TONE } from '@/lib/keepalive';
export { ALL_KINDS } from '@/lib/kinds';
export * from '@/lib/menu';
export * from '@/lib/meter';
export * from '@/lib/pattern';
export * as modelPatterns from '@/lib/patterns';
export * from '@/lib/presets';
export * from '@/lib/quota';
export { STATUS_TONE } from '@/lib/quota';
export * from '@/lib/requests';
export * from '@/lib/requestsLink';
export * from '@/lib/resets';
export * from '@/lib/rings';
export * from '@/lib/routingLog';
// filterBar and routingLog both export a type Chip, which leaves the two star exports ambiguous. No unit file reads a
// type, so routingLog's takes the name.
export type { Chip } from '@/lib/routingLog';
export * from '@/lib/selection';
export * from '@/lib/snippet';
export * from '@/lib/stripFacts';
export * from '@/lib/tokenBar';
export * from '@/lib/trend';
export * from '@/lib/unit';
export * from '@/lib/windows';
export { MockApi, installMockClock } from '@/mock';
export { ACCOUNTS } from '@/mock/accounts';
export { breakdownOf, burnOf, placementsOf, refusalCategoriesOf, rewritesOf } from '@/mock/analytics';
export { windowFitOf } from '@/mock/fit';
export { leadOf } from '@/mock/lead';
export { SESSIONS, sessionsListedAt } from '@/mock/operations';
export { keyById, poolById } from '@/mock/pools';
export { ALL_ROLLUPS, REQUESTS, requestById } from '@/mock/requests';
export { GUARDRAIL_STORY_IDS, SESSION_IDS, STORY_IDS, UNSEEDED_IDS } from '@/mock/requests';
export { ROUTER_RESTARTED_AT, inOverageAt, pinReadAt } from '@/mock/requests';
export { ROUTING_EVENTS } from '@/mock/routingLog';
export { NIGHTLY_CAP_RAISED, NOW } from '@/mock/time';
export { fakeClock } from '../smoke/clock';

/** A case reads the mock's answer and not the time that the answer takes in a browser. */
export const NO_WAIT = { now: () => Date.now(), setTimeout: (fn: () => void) => Number(setTimeout(fn, 0)) };
installMockClock(NO_WAIT);
