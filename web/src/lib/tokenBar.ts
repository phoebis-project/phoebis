import type { CostSplit, Usage } from '@/api/types';
import { TOKEN_SERIES } from '@/components/charts/theme';
import { fmtInt, joinPresent, plural, tokensTotal } from '@/lib/format';

export interface TokenSegment {
  count: number;
  key: (typeof TOKEN_SERIES)[number]['key'];
  label: string;
  share: number;
  slot: number;
}

const TOKEN_WORD = Object.fromEntries(TOKEN_SERIES.map((s) => [s.key, s.label])) as Record<TokenSegment['key'], string>;
/** The Tokens chart's word for a kind, which the Cost split's parts and the dollar columns name the kind by too. */
export const tokenWord = (key: TokenSegment['key']): string => TOKEN_WORD[key];

/** The routes answer one output sum, so each view that splits it into thinking and plain output reads the rest here. */
export const plainOutputOf = (t: { output: number; thinking: number }): number => Math.max(0, t.output - t.thinking);

/** The sentence on what the legend's Output leaves out: the request's whole output count and its thinking share,
 *  undefined for a request with no output. */
export const outputHover = (usage: Pick<Usage, 'output' | 'thinking'>): string | undefined =>
  usage.output > 0 ? `Output is ${plural(usage.output, 'token')} in all, ${fmtInt(usage.thinking)} of them thinking.` : undefined;

/** The figures behind the Tokens chart's kinds, a request's token counts or a dollar split by token kind: the plain
 *  output is the output less its thinking share. */
export const countsOf = (usage: Pick<Usage, 'cacheRead' | 'cacheWrite1h' | 'cacheWrite5m' | 'input' | 'output' | 'thinking'>): Record<TokenSegment['key'], number> => ({
  cacheRead: usage.cacheRead,
  cacheWrite1h: usage.cacheWrite1h,
  cacheWrite5m: usage.cacheWrite5m,
  plainOutput: plainOutputOf(usage),
  thinking: usage.thinking,
  uncachedInput: usage.input,
});

/** The fee of the web searches is no token kind, so the dollar columns and the dollar rings name it by this word. */
export const WEB_SEARCH_WORD = 'Web search';
export const partsOf = (cost: CostSplit) => ({ ...countsOf(cost), webSearch: cost.webSearch });
/** The dollar table's sort ids, which a saved address names, so each keeps its spelling. */
const DOLLAR_IDS: Record<TokenSegment['key'], string> = { cacheRead: 'cache_read', cacheWrite1h: 'cache_write_1h', cacheWrite5m: 'cache_write_5m', plainOutput: 'output', thinking: 'thinking', uncachedInput: 'input' };
/**
 * The parts of a split in dollars, in the order the dollar rings, the dollar table's cells and its sort columns read
 * them. The fee is no token kind, so it joins the parts here and stays out of `TOKEN_SERIES`.
 */
export const DOLLAR_PARTS = [...TOKEN_SERIES.map((s) => ({ id: DOLLAR_IDS[s.key], key: s.key, label: s.key === 'uncachedInput' ? 'Input' : s.label, slot: s.slot })), { id: 'web_search', key: 'webSearch', label: WEB_SEARCH_WORD, slot: 4 }] as const;

/**
 * The request's token kinds in the Tokens chart's order, each with its count and its share of the total. A kind with
 * no tokens is left out, and the plain output is the output less its thinking share.
 */
export function tokenSegments(usage: Usage): TokenSegment[] {
  const total = tokensTotal(usage);
  if (total <= 0) return [];
  const counts = countsOf(usage);
  return TOKEN_SERIES.filter((s) => counts[s.key] > 0).map((s) => ({ count: counts[s.key], key: s.key, label: s.label, share: counts[s.key] / total, slot: s.slot }));
}

/**
 * The bar's spoken label: the total and each kind's count, "no tokens" at zero. Where the request holds output, the
 * legend's hover on the output follows, since a screen reader reads the track's label and none of its segments' titles.
 */
export function tokenBarLabel(usage: Usage): string {
  const total = tokensTotal(usage);
  if (total <= 0) return 'no tokens';
  const kinds = `${plural(total, 'token')}: ${tokenSegments(usage)
    .map((s) => `${s.label} ${fmtInt(s.count)}`)
    .join(', ')}`;
  return joinPresent([kinds, outputHover(usage)], '. ');
}
