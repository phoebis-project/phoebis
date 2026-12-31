import { memo, useCallback, useEffect, useId, useMemo, useRef, useState } from 'react';
import { Link, useLocation, useNavigate, useParams, type Location, type To } from 'react-router-dom';
import { CartesianGrid, Line, LineChart, ResponsiveContainer, Tooltip, XAxis, YAxis } from 'recharts';
import { api, ApiError } from '@/api';
import { isStaleEdit, quietly } from '@/api/http';
import type { Account, AllowanceAccount, AllowanceReset, AllowanceWindow, PairingConfirmed, PairingPreview, PairingSession, QuotaHistory, ReconciliationsAnswer, Settings, SubscriptionCosts } from '@/api/types';
import { useSession } from '@/app/session';
import { useAppSettings } from '@/app/settings';
import { CatalogDialog } from '@/components/CatalogDialog';
import { CHART_HEIGHT, PCT_AXIS } from '@/components/charts/theme';
import { useChartInk } from '@/components/charts/useChartInk';
import { Legend, timeTip } from '@/components/charts/Tooltip';
import { CoolingDown } from '@/components/CoolingDown';
import { FastLane } from '@/components/FastLane';
import { FilterBar } from '@/components/FilterBar';
import { MeterRatio } from '@/components/MeterRatio';
import { SortControl } from '@/components/SortControl';
import { IconPencil, IconPlus, IconWarning } from '@/components/ui/icons';
import { PopoverHost, useHold, useHoldHost } from '@/components/ui/Popover';
import { Badge, Button, Card, ConfirmDialog, CopyButton, Descriptions, Dialog, EmptyState, ErrorState, Field, Input, KeyValue, Meter, MeterAbsent, Refusal, Segmented, Skeleton } from '@/components/ui/primitives';
import { WindowTriple } from '@/components/ui/QuotaBars';
import { SpeedChip } from '@/components/ui/SpeedChip';
import { accountUses, type AccountUse } from '@/lib/accountUses';
import { accountHref, accountMeterHref, ACCOUNTS_CODEC, ACCOUNT_SORT_KEYS, REQUESTS_CODEC, requestsHref, sortDirOf, type AccountsAddress } from '@/lib/address';
import { ALLOWANCE_SUBTITLE, FREE_NOTE, allowanceFigure, allowanceSpan, allowanceWindows, drawnInstant, drawnRows, drawsFreeNote, newestResets, ownShareHover, pairOf, pollAwaited, resetHover, resetInstant, weeklyResetsKey, weeksFigure, type AllowanceFigure } from '@/lib/allowance';
import { hintPlan } from '@/lib/analytics';
import { clock } from '@/lib/clock';
import { ACCOUNTS_DIMENSIONS } from '@/lib/filterBar';
import { fmtAbsolute, fmtDate, fmtDated, fmtDayMonth, fmtDayShort, fmtDuration, fmtEndsIn, fmtInt, fmtMinor, fmtRelative, messageOf, pct, plural, upperFirst } from '@/lib/format';
import { accountPatchOf, advancesOwnToken, derivedId, endZoneLabel, FEATURE_LABEL, subscriptionEndFormOf, subscriptionEndRefusal, tickCanceled, type SubscriptionEndForm } from '@/lib/forms';
import { useAsync, useHandOn, useLatest, useNow, useQueryFilters, type Loaded } from '@/lib/hooks';
import { byWindow, meterGroups } from '@/lib/meter';
import { ACCOUNT_STATUSES, STATUS_LABEL, STATUS_TONE, accountCooldown, canceledEndOf, isQuotaListed, largestShare, noWindowSentence, planExtraUsage, planOverage, planWordLabel, readWindows, resetOf, slowedOf } from '@/lib/quota';
import { aroundSubject, logHref } from '@/lib/routingLog';
import { slowDownChip } from '@/lib/selection';
import { orderRows, type SortFigure } from '@/lib/sort';
import { MINUTE } from '@/lib/time';
import { joinTrend } from '@/lib/trend';
import type { WeekPosition } from '@/lib/unit';
import { windowLabelOf, windowWord } from '@/lib/windows';

/** The Status dimension's options, in the labels' order. */
const STATUS_OPTIONS = { status: ACCOUNT_STATUSES.map((s) => ({ label: STATUS_LABEL[s], value: s })) };
/** A save the router refused, as the editor's callout draws it. `stale` marks a row that moved under the editor. */
type EditorRefusal = { message: string; stale: boolean };
const END_HINT = "The date the plan's billing settings show as its end. An annual plan is marked canceled in its final month only. The time is in this browser's zone.";
/** Where an API-key account takes a new key: the console pairs subscription accounts alone. */
const KEY_ROUTE = 'PATCH /admin/accounts/{id}';
/**
 * With auto reload off, how often the page reads the list while a pairing's first reading is in flight, and for how
 * long.
 */
const FIRST_READING_EVERY_MS = 2_000;
const FIRST_READING_FOR_MS = 30_000;
/**
 * An account's address that keeps the list's query and hash, so opening an account leaves the filters standing. The
 * address hook keeps the location for its own writes alone.
 */
const accountAt = (location: Location, id: string): To => ({ hash: location.hash, pathname: accountHref(id), search: location.search });

export function AccountsPage() {
  const { accountId } = useParams();
  const location = useLocation();
  const navigate = useNavigate();
  const { address, filters, update } = useQueryFilters(ACCOUNTS_CODEC);
  const [addOpen, setAddOpen] = useState(false);
  const [pairing, setPairing] = useState<{ start: PairingTarget; label: string; repair: boolean } | null>(null);
  const [intervalMs, setIntervalMs] = useState(5_000);
  // Counts the bar's Refresh presses, so a detail read that skips the list's cadence still reads again on one.
  const [generation, setGeneration] = useState(0);
  // A save in flight or an editor open in the detail holds the list as a dialog does, through the page's host.
  const { cause: pauseCause, host } = useHoldHost();
  const accounts = useAsync(() => api.listAccounts(), [], { paused: pauseCause !== null, refreshMs: intervalMs });
  // The cost model the allowance block's figures price through, read once per visit: nothing in it depends on the
  // account a detail opens, and the block's Try again reads it again.
  const settings = useAsync(() => api.getSettings(), []);
  const now = useNow();
  const { notify, notifyFailure } = useSession();
  const refresh = () => {
    setGeneration((g) => g + 1);
    void accounts.reload();
  };

  // The row that this page's delete removed, by its id and its revision, and whether the address has left that id. A
  // failed read behind the delete keeps the list from before it, so the page leaves that row out until a loaded list
  // no longer holds it. An account created again under the id answers another revision, so the pair hides the deleted
  // row and never its successor. The read that drops the row lands a render ahead of the move to /accounts, so the
  // guard clears only once the address has left the id.
  const [deleted, setDeleted] = useState<{ id: string; left: boolean; revision: number } | null>(null);
  if (deleted !== null && !deleted.left && accountId !== deleted.id) setDeleted({ ...deleted, left: true });
  else if (deleted !== null && deleted.left && accounts.data !== null && !accounts.data.some((a) => a.id === deleted.id && a.revision === deleted.revision)) setDeleted(null);
  const loaded = useMemo(() => (accounts.data === null || deleted === null ? accounts.data : accounts.data.filter((a) => a.id !== deleted.id || a.revision !== deleted.revision)), [accounts.data, deleted]);
  const dir = sortDirOf(ACCOUNT_SORT_KEYS, filters);
  const list = useMemo(() => {
    const { search, sort, status } = filters;
    const rows = (loaded ?? []).filter((a) => {
      if (status !== 'all' && a.status !== status) return false;
      const q = search.trim().toLowerCase();
      return !q || a.label.toLowerCase().includes(q) || (a.email ?? '').toLowerCase().includes(q) || (a.plan ?? '').toLowerCase().includes(q);
    });
    const figures: Record<AccountsAddress['sort'], (a: Account) => SortFigure> = {
      name: (a) => a.label,
      reset5h: (a) => resetOf(a, '5h', now),
      reset7d: (a) => resetOf(a, '7d', now),
      status: (a) => a.status,
      // Most used reads the plan windows alone, so the Fable week's share stays out of it.
      usage: (a) => largestShare(a.windows),
    };
    return orderRows(rows, figures[sort], dir, (a) => a.label);
  }, [loaded, dir, filters, now]);

  const selected = loaded?.find((a) => a.id === accountId) ?? null;
  const listedIds = useMemo(() => new Set((accounts.data ?? []).map((a) => a.id)), [accounts.data]);
  // The account whose first usage poll a confirm started, whether the pairing created its row or filled a slot, until
  // the list's row for it carries a window or the list no longer holds it. Until a loaded list holds the row, `listed`
  // is false and the row counts as held, so a failed read behind the confirm keeps the page reading the list.
  const [awaiting, setAwaiting] = useState<{ id: string; listed: boolean } | null>(null);
  if (awaiting !== null && !awaiting.listed) {
    if (listedIds.has(awaiting.id)) setAwaiting({ ...awaiting, listed: true });
  } else if (awaiting !== null && accounts.data !== null) {
    const row = accounts.data.find((a) => a.id === awaiting.id);
    if (row === undefined || readWindows(row).length > 0) setAwaiting(null);
  }
  // The effect below keys on the id alone, so the flip of `listed` does not restart its span.
  const awaitingId = awaiting?.id ?? null;
  // With auto reload off nothing else reads the row again, so the page reads the list on its own while the reading is
  // in flight. A read that falls due under a dialog, an editor or a menu is skipped, as the auto reload holds there,
  // and so is one that falls due while a list read is out, since a new read would replace that one and drop its answer,
  // which a pairing's move waits on. The timer reads the pause, the read state and the reload through a ref, so neither
  // restarts the span nor shifts the cadence.
  const reread = useLatest({ loading: accounts.loading, paused: pauseCause !== null, reload: accounts.reload });
  useEffect(() => {
    if (awaitingId === null || intervalMs !== 0) return;
    const from = clock.now();
    let timer = 0;
    const step = () => {
      if (!reread.current.paused && !reread.current.loading) void reread.current.reload();
      if (clock.now() - from < FIRST_READING_FOR_MS) timer = clock.setTimeout(step, FIRST_READING_EVERY_MS);
    };
    timer = clock.setTimeout(step, FIRST_READING_EVERY_MS);
    return () => clock.clearTimeout(timer);
  }, [awaitingId, intervalMs, reread]);
  // A bare /accounts leads to the router's first account the list shows, so the detail never opens on a row the filters
  // hide. Where they hide every row it is the router's first. The list leaves out a row that this page just deleted,
  // and any other id the list lacks keeps its URL for the note.
  const first = loaded?.find((a) => list.includes(a)) ?? loaded?.[0];
  useEffect(() => {
    if (accountId === undefined && first !== undefined) void navigate(accountAt(location, first.id), { replace: true });
  }, [accountId, first, location, navigate]);
  // A delete's and a pairing's moves wait for the list read, so each reads where the operator stands once the read has
  // answered: an account opened or a filter changed in between stands.
  const here = useLatest({ accountId, location });
  const leaveDeleted = (id: string) => {
    if (here.current.accountId === id) void navigate('/accounts');
  };
  const paired = async (preview: PairingPreview, confirmed: PairingConfirmed) => {
    const start = pairing?.start ?? null;
    // The account open at the confirm. Behind the read the page moves only while the operator still stands there,
    // or from the bare address of an empty registry.
    const from = here.current.accountId;
    setPairing(null);
    notify(`Paired ${preview.email}`);
    if (confirmed.firstPollInFlight) setAwaiting({ id: confirmed.accountId, listed: false });
    await accounts.reload();
    if (start !== null && 'id' in start && (from === undefined || here.current.accountId === from)) void navigate(accountAt(here.current.location, start.id));
  };

  return (
    <PopoverHost.Provider value={host}>
      <div className="accounts">
        <FilterBar
          address={address}
          count={accounts.data === null ? '' : plural(list.length, 'account')}
          dimensions={ACCOUNTS_DIMENSIONS}
          filters={filters}
          options={STATUS_OPTIONS}
          placeholder="Search accounts"
          refresh={{ intervalMs, onIntervalChange: setIntervalMs, onRefresh: refresh, paused: pauseCause, refreshTitle: 'Reads the list again now' }}
          update={update}
        >
          <SortControl keys={ACCOUNT_SORT_KEYS} onChange={update} value={filters} />
          <Button variant="primary" icon={<IconPlus size={14} />} onClick={() => setAddOpen(true)}>
            Add account
          </Button>
        </FilterBar>
        <aside className="accounts__list">
          <ul className="plain-list account-rows">
            {!loaded
              ? accounts.error
                ? (
                    <li>
                      <ErrorState title="Could not load the accounts" body={accounts.error} retry={accounts.reload} />
                    </li>
                  )
                : [0, 1, 2].map((i) => (
                    <li key={i} className="account-row">
                      <Skeleton width="70%" />
                      <Skeleton height={4} />
                    </li>
                  ))
              : loaded.length === 0
                ? (
                    <li>
                      <EmptyState
                        title="The router holds no account yet"
                        body="Add an account to route requests."
                        action={
                          <Button size="sm" onClick={() => setAddOpen(true)}>
                            Add account
                          </Button>
                        }
                      />
                    </li>
                  )
                : list.map((a) => <AccountRow key={a.id} account={a} active={a.id === accountId} now={now} />)}
            {loaded && loaded.length > 0 && list.length === 0 && (
              <li>
                <EmptyState title="No accounts match" body="Clear the search or the status filter." />
              </li>
            )}
          </ul>
        </aside>
        <section className="accounts__detail">
          {/* The selected account's detail, a skeleton until the list loads, the note for an id the loaded list does
              not hold, and the words of an empty registry. A bare /accounts draws no note while the redirect above
              moves it, and neither does the address of the row this page just deleted until the move leaves it: each
              draws nothing, or the words of an empty registry where the list holds no other row. Once the address
              has left the deleted row's id, a return to it draws the note. */}
          {selected ? (
            <Descriptions>
              {/* Keyed by the account, so a save still running when the operator moves on answers into its own
                  unmounted detail and never moves the token of an editor another account opened. */}
              <AccountDetail key={selected.id} account={selected} awaitingReading={awaiting?.id === selected.id} generation={generation} now={now} onFailure={notifyFailure} onToast={notify} onPair={(repair) => setPairing({ start: { accountId: selected.id }, label: selected.label, repair })} onChanged={accounts.reload} onDeleted={() => setDeleted({ id: selected.id, left: false, revision: selected.revision })} afterDelete={() => leaveDeleted(selected.id)} settings={settings} />
            </Descriptions>
          ) : loaded === null ? (
            <Skeleton height={400} />
          ) : accountId !== undefined && (deleted === null || deleted.left || accountId !== deleted.id) ? (
            <EmptyState
              title={`No account holds the id ${accountId}`}
              body="The ledger keeps its requests."
              action={<Link to={requestsHref({ ...REQUESTS_CODEC.defaults, accounts: [accountId] })}>Open its requests</Link>}
            />
          ) : loaded.length === 0 ? (
            <EmptyState title="No account to show" body="Add an account to see its detail here." />
          ) : null}
        </section>
        <AddAccountDialog
          open={addOpen}
          existingIds={listedIds}
          onClose={() => setAddOpen(false)}
          onDone={(done) => {
            setAddOpen(false);
            // An OAuth account is written when its pairing confirms, so there is nothing to reload yet.
            if (done.kind === 'oauth') setPairing({ start: { id: done.id, session: done.session }, label: done.label, repair: false });
            else {
              void accounts.reload();
              notify('API key added');
            }
          }}
        />
        <PairingDialog
          pairing={pairing}
          onClose={() => setPairing(null)}
          onPaired={(preview, confirmed) => void paired(preview, confirmed)}
        />
      </div>
    </PopoverHost.Provider>
  );
}

function AccountRow({ account, active, now }: { account: Account; active: boolean; now: number }) {
  const location = useLocation();
  const slowed = slowedOf(account, now);
  const extra = planExtraUsage(account);
  return (
    <li>
      <Link to={accountAt(location, account.id)} className={`account-row ${active ? 'is-active' : ''}`}>
        <div className="account-row__head">
          <span className="account-row__name">{account.label}</span>
          {account.plan && <Badge tone="neutral">{account.plan}</Badge>}
          {/* The compact 5-hour bar has no room for the speed chip beside its label, so the chip stands by the
              status. */}
          <SpeedChip {...slowDownChip(slowed, now)} />
          <Badge tone={STATUS_TONE[account.status]} dot>
            {STATUS_LABEL[account.status]}
          </Badge>
        </div>
        {account.email && <div className="account-row__sub mono muted">{account.email}</div>}
        <WindowTriple account={account} now={now} compact />
        <div className="account-row__foot">
          <span className="muted">{account.pool ? `pool ${account.pool.poolId}` : 'no pool'}</span>
          {extra?.inUse && <Badge tone="serious">Overage</Badge>}
          {extra?.enabled && !extra.inUse && <span className="muted">extra usage on</span>}
        </div>
      </Link>
    </li>
  );
}

function AccountDetail({ account, afterDelete, awaitingReading, generation, now, onFailure, onToast, onPair, onChanged, onDeleted, settings }: { account: Account; afterDelete: () => void; awaitingReading: boolean; generation: number; now: number; onChanged: () => Promise<void>; onDeleted: () => void; onFailure: (m: string) => void; onPair: (repair: boolean) => void; onToast: (m: string) => void; settings: Loaded<Settings> }) {
  const { week } = useAppSettings();
  // An API-key account and a usage-based seat report no plan window, so neither draws the allowance block or the trend,
  // nor reads their routes.
  const allowanceShown = account.kind === 'oauth' && !account.usageBased;
  const history = useAsync(() => (allowanceShown ? api.getQuotaHistory(account.id) : Promise.resolve(null)), [account.id, allowanceShown]);
  // The hook answers a new `reload` on each render, which would end the trend chart's memo.
  const latestReload = useLatest(history.reload);
  const reloadHistory = useCallback(() => latestReload.current(), [latestReload]);
  // A weekly row changes once a week, so the block reads again on the bar's Refresh and once the list's poll answers a
  // weekly window past its reset, never at the list's cadence. The route ends the week at the term's end, which moves
  // with a saved or cleared end and with the plan-ended flag while the windows keep their resets, so those read again
  // too. A trial end needs none, since the route lists it once the flag follows it. A used limit reset is the one case
  // that reads at the account's own polls, until the answer lists the use.
  const weeklyResetsAt = weeklyResetsKey([account]);
  // Behind a used limit reset the router writes the use's row at a usage poll, so the block reads again at each clean
  // poll of the account until its answer holds the row. The key keeps its last poll once the row is in, so the end of
  // the wait reads nothing.
  const [awaited, setAwaited] = useState<string | null>(null);
  const allowance = useAsync(() => (allowanceShown ? api.getAnalyticsUnusedAllowance(allowanceSpan(clock.now()), { accountIds: [account.id] }) : Promise.resolve(null)), [account.id, generation, weeklyResetsAt, account.canceled, account.subscription?.endsAt ?? null, account.planEndedAt, awaited]);
  // The key reads the last answer that landed, which the hook keeps through a failed read, so a failed read ends no
  // wait.
  const next = pollAwaited(account, allowance.data);
  if (next !== null && next !== awaited) setAwaited(next);
  // The ledger reconciles hourly, so the drift card reads once per account and on the bar's Refresh, never at the
  // list's cadence, and it reconciles plan windows alone, which neither an API-key account nor a seat reports.
  const drift = useAsync(() => (allowanceShown ? api.getAnalyticsReconciliations({ accountIds: [account.id] }) : Promise.resolve(null)), [account.id, generation]);
  const [busy, setBusy] = useState(false);
  const [catalogOpen, setCatalogOpen] = useState(false);
  const [confirm, setConfirm] = useState<{ body: string; danger?: boolean; label: string; onConfirm: () => void; title: string } | null>(null);
  const [deleting, setDeleting] = useState(false);
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState('');
  // The revision the title editor opened with; the end editor's form carries its own, and this editor has no form.
  const [labelRevision, setLabelRevision] = useState(0);
  // Null while the subscription end is not being edited.
  const [endForm, setEndForm] = useState<SubscriptionEndForm | null>(null);
  // One refusal per editor, so neither shows the other's.
  const [labelRefused, setLabelRefused] = useState<EditorRefusal | null>(null);
  const [endRefused, setEndRefused] = useState<EditorRefusal | null>(null);
  // A save's answer until `onChanged`'s reload replaces the row, so an editor opened in between opens on the row the
  // save wrote rather than the one it replaced.
  const [answered, setAnswered] = useState<Account | null>(null);
  const [answeredFor, setAnsweredFor] = useState(account);
  if (answeredFor !== account) {
    setAnsweredFor(account);
    setAnswered(null);
  }
  const current = answered ?? account;
  // The list holds its refresh while anything here is open or running, and the hold leaves with the detail: the guard
  // `deleted`, set at the delete's answer, takes the row out of the loaded list, so the detail can unmount before
  // `busy` clears.
  useHold(busy || editing || endForm !== null, 'dialog');
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  // An editor's Save and Cancel leave with it, so they hand the focus to the button that opened it.
  const handOn = useHandOn();
  const editLabelId = useId();
  const editEndId = useId();
  const endRefusal = endForm ? subscriptionEndRefusal(endForm) : null;
  const endsLabel = endZoneLabel();
  const endsAt = canceledEndOf(account);
  const trialEndsAt = account.subscription?.trialEndsAt ?? null;

  const isOauth = account.kind === 'oauth';
  // A flagged account reports its flag as the status, so routing is the only honest read of whether it takes requests.
  const paused = !account.routingEnabled;
  const cooldown = accountCooldown(account.cooldowns);
  const extra = account.extraUsage;
  const planExtra = planExtraUsage(account);
  const overage = planOverage(account);
  // The router withholds every window of a row whose term ended or that is not paired or needs re-auth, so its empty
  // trend reads the Usage card's sentence, where another account's names the first sample to come.
  const trendWithheld = !isQuotaListed(account);
  const trendEmptyTitle = trendWithheld ? 'No samples in the last 7 days' : 'No samples yet';
  const trendEmptyBody = trendWithheld ? noWindowSentence(account, now) : 'Quota samples appear after the first successful quota fetch.';
  /**
   * The router's answer once it took the change, null once it refused. An editor's refusal reaches its own callout, or
   * the failure toast naming the account once the operator left it, since the callout left with the detail. The action
   * runs quietly, so the API layer reports none of its calls. The quiet window closes at the action's first await, so
   * each action starts its write ahead of it. A `next` step runs once the list has been read again, with the detail
   * busy until then.
   */
  const run = async <T,>(action: () => Promise<T>, done: string | ((result: T) => string), onRefused?: (refusal: EditorRefusal) => void, next?: () => void): Promise<{ answer: T } | null> => {
    setBusy(true);
    try {
      const answer = await quietly(action);
      onToast(typeof done === 'string' ? done : done(answer));
      if (next === undefined) void onChanged();
      else {
        await onChanged();
        next();
      }
      return { answer };
    } catch (e) {
      const message = messageOf(e);
      // A stale refusal says the row moved under the editor: the edit is about values that are gone, so the operator
      // reloads and re-applies it rather than saving over what someone else wrote.
      if (onRefused && !mounted.current) onFailure(`Save on ${account.label} refused: ${message}`);
      else if (onRefused) onRefused({ message, stale: isStaleEdit(e) });
      else onFailure(message);
      return null;
    } finally {
      setBusy(false);
    }
  };
  const act = (title: string, body: string, label: string, action: () => Promise<unknown>, done: string, danger = false) => setConfirm({ title, body, label, danger, onConfirm: () => void run(action, done) });
  // The editors close only once the router took the change, so a refusal leaves what was typed in front of the
  // operator. A save the router took moves the row's token one past the one it sent, which the other open editor holds
  // too when both opened on the same row, so that editor takes the answer's token rather than meet the fence over the
  // operator's own write.
  const save = async () => {
    const sent = labelRevision;
    setLabelRefused(null);
    const saved = await run(() => api.renameAccount(account.id, draft.trim(), sent), 'Label saved', setLabelRefused);
    if (!saved) return;
    const { revision } = saved.answer;
    setAnswered(saved.answer);
    setEndForm((form) => (form && advancesOwnToken(sent, revision, form.revision) ? { ...form, revision } : form));
    handOn(() => document.getElementById(editLabelId));
    setEditing(false);
  };
  const saveEnd = async (form: SubscriptionEndForm) => {
    const patch = accountPatchOf(form);
    // Save is held while the editor refuses the form, and the callout beside the field already states the refusal.
    if (patch === null) return;
    setEndRefused(null);
    const saved = await run(() => api.updateAccount(account.id, patch, form.revision), 'Subscription end saved', setEndRefused);
    if (!saved) return;
    const { revision } = saved.answer;
    setAnswered(saved.answer);
    setLabelRevision((held) => (advancesOwnToken(form.revision, revision, held) ? revision : held));
    handOn(() => document.getElementById(editEndId));
    setEndForm(null);
  };
  const cancelLabel = () => {
    handOn(() => document.getElementById(editLabelId));
    setEditing(false);
    if (labelRefused?.stale) void onChanged();
    setLabelRefused(null);
  };
  const cancelEnd = () => {
    handOn(() => document.getElementById(editEndId));
    setEndForm(null);
    if (endRefused?.stale) void onChanged();
    setEndRefused(null);
  };
  // The two editors' refusal callouts. A stale one offers Reload, the editor's Cancel, which reads the lists again.
  const staleCallout = (refusal: EditorRefusal, onReload: () => void) => (
    <Refusal>
      {refusal.message}
      {refusal.stale && (
        <>
          {' '}
          <Button size="sm" variant="ghost" onClick={onReload}>
            Reload
          </Button>
        </>
      )}
    </Refusal>
  );

  return (
    <div className="detail">
      <header className="detail__head">
        <div className="detail__ident">
          <h2 className="detail__title">
            {editing ? (
              <span className="row">
                {/* Held while a save runs: its answer closes the editor, which would drop anything typed meanwhile. */}
                <Input aria-label="Label" value={draft} onChange={(e) => setDraft(e.target.value)} style={{ width: 200 }} autoFocus disabled={busy} />
                <Button size="sm" variant="primary" busy={busy} disabled={draft.trim() === ''} onClick={() => void save()}>
                  Save
                </Button>
                <Button size="sm" variant="ghost" disabled={busy} onClick={cancelLabel}>
                  Cancel
                </Button>
              </span>
            ) : (
              <>
                {account.label}
                <button
                  id={editLabelId}
                  type="button"
                  className="icon-btn"
                  aria-label="Edit label"
                  onClick={() => {
                    setDraft(current.label);
                    setLabelRevision(current.revision);
                    setLabelRefused(null);
                    setEditing(true);
                  }}
                >
                  <IconPencil size={14} />
                </button>
              </>
            )}
          </h2>
          {/* Under the title rather than in it: an h2 holds inline content alone. */}
          {editing && labelRefused && staleCallout(labelRefused, cancelLabel)}
          {account.email && <p className="detail__sub mono">{account.email}</p>}
          <div className="detail__badges">
            <Badge tone={STATUS_TONE[account.status]} dot>
              {STATUS_LABEL[account.status]}
            </Badge>
            {account.credential.quarantined && (
              <Badge tone="critical" title={account.status === 'reauth_required' ? "the last refresh's outcome is uncertain, so a re-pair settles it" : "the last refresh's outcome is uncertain, so the next refresh retries it, and a re-pair settles it now"}>
                quarantined
              </Badge>
            )}
            {cooldown && (
              <Badge tone="warning" title={fmtAbsolute(cooldown.until)}>
                cooldown ends {fmtRelative(cooldown.until, now)}
              </Badge>
            )}
            {planExtra?.inUse && <Badge tone="serious">Overage active</Badge>}
            {!account.routingEnabled && account.status !== 'paused' && <Badge tone="neutral">Routing paused</Badge>}
          </div>
          {/* A usage sample reports overage without a start, and a line counting from nothing would say nothing. */}
          {overage?.inUse && overage.since && (
            <p className="detail__sub" title={fmtAbsolute(overage.since)}>
              Overage since {fmtRelative(overage.since, now)}
            </p>
          )}
        </div>
        <div className="detail__actions">
          {isOauth ? (
            <Button variant={account.status === 'unpaired' || account.status === 'reauth_required' ? 'primary' : undefined} busy={busy} onClick={() => onPair(Boolean(account.credential.refreshTokenExpiresAt))}>
              {account.credential.refreshTokenExpiresAt ? 'Re-pair' : 'Pair'}
            </Button>
          ) : (
            <Button
              variant="primary"
              busy={busy}
              onClick={() =>
                act(
                  'Verify account',
                  'Sends a models request to the upstream with the stored key and reports the status.',
                  'Verify',
                  async () => {
                    const r = await api.verifyAccount(account.id);
                    if (!r.ok) throw new Error(`Upstream answered ${r.status}`);
                  },
                  'Verify: upstream answered 200',
                )
              }
            >
              Verify
            </Button>
          )}
          <Button
            busy={busy}
            onClick={() => {
              // A resume gives back what the pause took and stops nothing, so it asks no confirmation.
              if (paused) void run(() => api.resumeAccount(account.id), 'Resumed');
              else
                act(
                  'Pause account',
                  "Paused accounts stay in their pool but receive no new sessions. Pinned sessions migrate on their next request. The account's claude.ai features keep working where a pool or a key selects it.",
                  'Pause',
                  () => api.pauseAccount(account.id),
                  'Paused',
                );
            }}
          >
            {paused ? 'Resume' : 'Pause'}
          </Button>
          <Button onClick={() => setCatalogOpen(true)}>Catalog</Button>
          {account.status === 'funding_required' && (
            <Button
              busy={busy}
              onClick={() =>
                act(
                  'Clear funding flag',
                  'Overage becomes eligible again on the next request. If the provider still refuses to fund it, the flag comes back with the new reason.',
                  'Clear',
                  () => api.clearFunding(account.id),
                  'Funding flag cleared',
                )
              }
            >
              Clear funding flag
            </Button>
          )}
          <Button
            variant="danger"
            busy={busy}
            onClick={() =>
              act(
                'Disconnect account',
                `Deletes ${account.label}'s credential. Pool memberships and request history stay, and ${isOauth ? 're-pairing stores the credential again' : `a new key through ${KEY_ROUTE} stores a credential again`}.`,
                'Disconnect',
                () => api.disconnectAccount(account.id),
                'Disconnected',
                true,
              )
            }
          >
            Disconnect
          </Button>
          <Button variant="danger" busy={busy} onClick={() => setDeleting(true)}>
            Delete account
          </Button>
        </div>
      </header>

      {account.status === 'reauth_required' && (
        <div className="callout callout--critical">
          <IconWarning size={16} />
          <div>
            <b>Routing is off for this account.</b>{' '}
            {isOauth ? `The refresh token was rejected (${account.credential.lastError}). Re-pair to restore it.` : `The upstream rejected the key (${account.credential.lastError}). Store a new one through ${KEY_ROUTE} to restore it.`}
          </div>
        </div>
      )}

      <div className="detail__pair">
        <Card
          title="Identity"
          className="card--fill"
          actions={
            // Kept while the editor is open, so the card's rows do not jump as the head loses its button.
            isOauth ? (
              <Button
                id={editEndId}
                size="sm"
                busy={endForm !== null}
                onClick={() => {
                  setEndRefused(null);
                  setEndForm(subscriptionEndFormOf(current));
                }}
              >
                Edit end
              </Button>
            ) : undefined
          }
        >
          <KeyValue
            className="kv--spread"
            rows={[
              // The kind decides the card, not the profile: an OAuth account has none until it is paired.
              ...(isOauth
                ? [
                    { label: 'Type', value: 'OAuth login' },
                    {
                      label: 'Plan',
                      title: account.subscription?.rateLimitTier || undefined,
                      // The start date is the paid subscription's, so it names nothing true once the plan ended, and
                      // the Plan ended row carries the end's instant.
                      value: account.subscription ? `${account.plan ?? '-'}${account.planEndedAt === null && account.subscription.since ? ` since ${fmtDate(account.subscription.since)}` : ''}` : 'unknown until paired',
                    },
                    { label: 'Rate-limit tier', value: account.subscription ? `${account.subscription.rateLimitTier}${account.usageBased ? ', usage-based' : ''}` : '-', mono: account.subscription !== null },
                    ...(endsAt ? [{ label: 'Ends', title: fmtAbsolute(endsAt), value: fmtEndsIn(endsAt, now) }] : []),
                    ...(account.planEndedAt ? [{ label: 'Plan ended', title: fmtAbsolute(account.planEndedAt), value: fmtRelative(account.planEndedAt, now) }] : []),
                    ...(trialEndsAt ? [{ label: 'Trial ends', title: fmtAbsolute(trialEndsAt), value: fmtEndsIn(trialEndsAt, now) }] : []),
                    { label: 'Organization', value: account.subscription?.organizationType ?? '-' },
                    { label: 'Billing type', value: account.subscription?.billingType ?? '-' },
                  ]
                : [
                    { label: 'Type', value: 'API key' },
                    { label: 'Windows', value: 'None reported, billed per token' },
                  ]),
              { label: 'Companion id', value: account.companionId, mono: true },
            ]}
          />
          {endForm && (
            <div className="capture" style={{ marginTop: 12 }}>
              <label className="row">
                <input type="checkbox" checked={endForm.canceled} disabled={busy} onChange={(e) => setEndForm(tickCanceled(endForm, e.target.checked))} />
                <span className="field__label">Canceled</span>
              </label>
              <Field label={endsLabel} hint={END_HINT}>
                <Input type="datetime-local" value={endForm.endsAt} disabled={busy} onChange={(e) => setEndForm({ ...endForm, endsAt: e.target.value })} style={{ width: 220 }} aria-label={endsLabel} />
              </Field>
              {endRefusal && <Refusal>{endRefusal}</Refusal>}
              {endRefused && staleCallout(endRefused, cancelEnd)}
              <span className="row">
                <Button size="sm" variant="primary" busy={busy} disabled={endRefusal !== null} onClick={() => void saveEnd(endForm)}>
                  Save
                </Button>
                <Button size="sm" variant="ghost" disabled={busy} onClick={cancelEnd}>
                  Cancel
                </Button>
              </span>
            </div>
          )}
          {isOauth && <p className="muted detail__note">Renewal date is not reported by the provider.</p>}
        </Card>

        <Card title="Usage" subtitle="Remaining share of each window" className="card--fill">
          {!account.usageBased && readWindows(account).length === 0 ? (
            <p className="muted">{awaitingReading ? 'The first quota reading is in flight.' : noWindowSentence(account, now)}</p>
          ) : (
            <WindowTriple account={account} now={now} others />
          )}
          {extra && (planExtra?.enabled || extra.disabledReason) && (
            <div className="extra-usage">
              {planExtra?.enabled && (
                <>
                  <div className="wbar__head">
                    <span className="wbar__label ellipsis">
                      Extra usage this month
                      {extra.inUse && (
                        <Badge tone="serious" title="Requests are currently billed as overage">
                          in use
                        </Badge>
                      )}
                    </span>
                    {/* A reading a head wrote carries no amounts, which would read as $0.00 of $0.00. */}
                    {extra.credits !== null && (
                      <span className="num">
                        {fmtMinor(extra.credits.used, extra.credits.currency, 2)} of {fmtMinor(extra.credits.limit, extra.credits.currency, 2)}
                      </span>
                    )}
                  </div>
                  {extra.credits !== null && (extra.credits.limit > 0 ? <Meter value={extra.credits.used / extra.credits.limit} tone="accent" label="Extra usage spend" /> : <MeterAbsent />)}
                </>
              )}
              {extra.disabledReason && (
                <div className="callout callout--warning extra-usage__flag">
                  <IconWarning size={14} />
                  <div>{extra.disabledReason}</div>
                </div>
              )}
            </div>
          )}
          <FastLane account={account} now={now} />
        </Card>
      </div>

      {allowanceShown && (
        <Card title="7-day trend" subtitle="Utilization of each window, sampled every 5 minutes">
          <TrendChart emptyBody={trendEmptyBody} emptyTitle={trendEmptyTitle} error={history.error} hasFable={account.fableWindow !== null} history={history.data} loading={history.loading} reload={reloadHistory} />
        </Card>
      )}

      {allowanceShown && (
        <div className="detail__grid detail__grid--meter">
          <AllowanceCard
            answer={allowance.data === null ? undefined : (allowance.data.accounts.find((a) => a.accountId === account.id) ?? null)}
            costs={settings.data?.subscriptionCosts ?? null}
            error={allowance.error ?? settings.error}
            holder={account}
            onRetry={() => {
              void allowance.reload();
              void settings.reload();
            }}
            week={week}
          />
          <DriftCard accountId={account.id} answer={drift.data} error={drift.error} onRetry={drift.reload} />
        </div>
      )}

      <div className="detail__grid">
        <CoolingDown
          title="Cooling down"
          busy={busy}
          now={now}
          rows={account.cooldowns.map((c) => ({ accountId: account.id, reason: c.reason, scope: c.scope, until: c.until }))}
          onClear={(row) =>
            act(
              'Clear cooldown',
              'The account becomes eligible immediately. If the account is still rate limited, the next request re-enters cooldown.',
              'Clear',
              () => api.clearCooldown(account.id, row.scope),
              'Cooldown cleared',
            )
          }
        />
        <div className="stack">
          <Card title="Pool">
            {account.pool === null ? (
              <p className="muted">Not a member of a pool.</p>
            ) : (
              <ul className="plain-list">
                <li className="row">
                  <Link to="/pools" className="mono">
                    {account.pool.poolId}
                  </Link>
                  <span className="muted">priority {account.pool.priority}</span>
                </li>
              </ul>
            )}
          </Card>
          <Card title="Credential">
            <KeyValue
              rows={
                isOauth
                  ? [
                      { label: 'Access token', value: account.credential.accessTokenExpiresAt ? `expires ${fmtRelative(account.credential.accessTokenExpiresAt, now)}` : '-', title: fmtAbsolute(account.credential.accessTokenExpiresAt) },
                      { label: 'Refresh token', value: account.credential.refreshTokenExpiresAt ? `expires ${fmtRelative(account.credential.refreshTokenExpiresAt, now)}` : '-', title: fmtAbsolute(account.credential.refreshTokenExpiresAt) },
                      { label: 'Last refresh', value: fmtRelative(account.credential.lastRefreshAt, now), title: fmtAbsolute(account.credential.lastRefreshAt) },
                      { label: 'Last error', value: account.credential.lastError ?? <span className="muted">none</span>, mono: Boolean(account.credential.lastError) },
                    ]
                  : [
                      { label: 'Secret', value: account.status === 'unpaired' ? `none, store one through ${KEY_ROUTE}` : 'stored encrypted at rest', mono: false },
                      { label: 'Last error', value: account.credential.lastError ?? <span className="muted">none</span>, mono: Boolean(account.credential.lastError) },
                    ]
              }
            />
          </Card>
          <Card title="Requests" actions={<Link to={logHref({ accounts: [account.id], ...aroundSubject(null, now) })}>Routing log</Link>}>
            <div className="req-totals">
              <div>
                <span className="stat__label">Last 24h</span>
                <span className="stat__value">{fmtInt(account.requests.last24h)}</span>
              </div>
              <div>
                <span className="stat__label">Last 7d</span>
                <span className="stat__value">{fmtInt(account.requests.last7d)}</span>
              </div>
              <div>
                <span className="stat__label">Lifetime</span>
                <span className="stat__value">{fmtInt(account.requests.lifetime)}</span>
              </div>
            </div>
          </Card>
        </div>
      </div>

      <CatalogDialog open={catalogOpen} accountId={account.id} label={account.label} now={now} onClose={() => setCatalogOpen(false)} />
      <ConfirmDialog open={confirm !== null} onClose={() => setConfirm(null)} title={confirm?.title ?? ''} body={confirm?.body ?? ''} confirmLabel={confirm?.label} danger={confirm?.danger} onConfirm={() => confirm?.onConfirm()} />
      <DeleteAccountDialog
        account={account}
        open={deleting}
        onClose={() => setDeleting(false)}
        onDelete={() =>
          void run(
            async () => {
              await api.deleteAccount(account.id);
              onDeleted();
            },
            'Deleted',
            undefined,
            afterDelete,
          )
        }
      />
    </div>
  );
}

const USES_CLOSE = 'Deleting it sets those selections to none, so the feature is refused there until an operator selects another account.';

const lineOf = (use: AccountUse): string => {
  switch (use.kind) {
    case 'key_feature':
      return `The key ${use.keyName} selects it for ${FEATURE_LABEL[use.feature]}.`;
    case 'member':
      return `It serves model requests in the pool ${use.poolName}.`;
    case 'pool_feature':
      return `The pool ${use.poolName} selects it for ${FEATURE_LABEL[use.feature]}.`;
  }
};

// The store holds no pool name and no key name unique, so a line's key reads its owner's id.
const listKeyOf = (use: AccountUse): string => (use.kind === 'key_feature' ? `key:${use.keyId}:${use.feature}` : use.kind === 'member' ? `member:${use.poolId}` : `pool:${use.poolId}:${use.feature}`);

/**
 * Delete account's confirmation, which names each use of the account above the deletion's sentence. It reads the pool
 * and key lists as it opens and holds Delete until both answered, so the operator never confirms a deletion whose uses
 * it could not show.
 */
function DeleteAccountDialog({ account, onClose, onDelete, open }: { account: Account; onClose: () => void; onDelete: () => void; open: boolean }) {
  // Once per opening, a closed dialog answering null with no request, so a reopening reads both lists anew.
  const pools = useAsync(() => (open ? api.listPools() : Promise.resolve(null)), [open]);
  const keys = useAsync(() => (open ? api.listKeys() : Promise.resolve(null)), [open]);
  // From the answers alone and never a loading flag, which a failed read clears as a landed one does.
  const uses = pools.current !== null && keys.current !== null ? accountUses(account.id, pools.current, keys.current) : null;
  const error = pools.error ?? keys.error;
  const retry = () => {
    if (pools.error !== null) void pools.reload();
    if (keys.error !== null) void keys.reload();
  };
  return (
    <ConfirmDialog
      open={open}
      onClose={onClose}
      onConfirm={onDelete}
      title="Delete account"
      body={`Removes ${account.label} from its pool and deletes it. Request history stays in the ledger.`}
      confirmLabel="Delete"
      confirmDisabled={uses === null}
      danger
    >
      {error !== null ? (
        <ErrorState title="Could not load where this account is in use" body={error} retry={retry} />
      ) : uses === null ? (
        <Skeleton height={60} />
      ) : (
        uses.length > 0 && (
          <>
            <p className="secondary">{`${account.label} is in use:`}</p>
            <ul className="plain-list secondary">
              {uses.map((use) => (
                <li key={listKeyOf(use)}>{lineOf(use)}</li>
              ))}
            </ul>
            {/* A membership alone leaves no selection behind to set to none. */}
            {uses.some((u) => u.kind !== 'member') && <p className="secondary">{USES_CLOSE}</p>}
          </>
        )
      )}
    </ConfirmDialog>
  );
}

/** A figure's text, a dash carrying the reason it reads none. */
function AllowanceText({ className, figure }: { className: string; figure: AllowanceFigure }) {
  return (
    <span className={className} title={figure.kind === 'unpriced' || figure.kind === 'none' ? figure.title : undefined}>
      {figure.text}
    </span>
  );
}

/**
 * "Allowance left at reset", one column per weekly window: the latest reset's figure in the Usage card's head shape
 * and its reset line, the three weeks before it, then the total. `answer` is undefined while the read runs and null
 * for an account the route lists no reset for. `holder` is the registry's account, whose display name the hover reads.
 */
function AllowanceCard({ answer, costs, error, holder, onRetry, week }: { answer: AllowanceAccount | null | undefined; costs: SubscriptionCosts | null; error: string | null; holder: Pick<Account, 'subscription'>; onRetry: () => void | Promise<void>; week: WeekPosition }) {
  return (
    <Card title="Allowance left at reset" subtitle={ALLOWANCE_SUBTITLE}>
      {error !== null ? (
        <ErrorState title="Could not load the weekly resets" body={error} retry={onRetry} />
      ) : answer === undefined || costs === null ? (
        <Skeleton height={120} />
      ) : answer === null ? (
        <p className="muted">{"No weekly reset recorded yet. The first shows once this account's week ends."}</p>
      ) : (
        <>
          <div className="allowance">
            {allowanceWindows(answer).map((w) => (
              <AllowanceColumn key={w.window} account={answer} costs={costs} holder={holder} week={week} window={w} />
            ))}
          </div>
          {drawsFreeNote(answer) && <p className="muted detail__note">{FREE_NOTE}</p>}
        </>
      )}
    </Card>
  );
}

const DRIFT_SUBTITLE = "The latest completed window of each kind, the upstream's rise over the router's priced share, and the windows off the band in 30 days";

/**
 * "Meter drift", one line per window kind the account's completed windows hold, in the windows' order: the newest
 * window's ratio, its end and the windows off the band over the trailing 30 days. `answer` is null while the read runs.
 */
function DriftCard({ accountId, answer, error, onRetry }: { accountId: string; answer: ReconciliationsAnswer | null; error: string | null; onRetry: () => void | Promise<void> }) {
  // The answer lands once per account and on Refresh, and the grouping sorts by parsed instants, so the list's poll and
  // the clock re-render the card from the same derivation.
  const groups = useMemo(() => {
    if (answer === null) return null;
    const rows = answer.reconciliations.filter((r) => r.accountId === accountId);
    return Object.values(meterGroups(rows)).flat().sort((a, b) => byWindow(a.window, b.window));
  }, [accountId, answer]);
  return (
    <Card title="Meter drift" subtitle={DRIFT_SUBTITLE} actions={<Link to={accountMeterHref(accountId)}>Meter</Link>}>
      {error !== null ? (
        <ErrorState title="Could not load the meter reconciliation" body={error} retry={onRetry} />
      ) : groups === null ? (
        <Skeleton height={60} />
      ) : groups.length === 0 ? (
        <p className="muted">No completed window yet</p>
      ) : (
        <KeyValue
          rows={groups.map((g) => ({
            label: windowWord(g.window),
            value: (
              <span className="meter-drift__line">
                <span className="meter-drift__ratio">
                  <MeterRatio row={g.latest} />
                </span>
                <span className="meter-drift__meta" title={`ended ${fmtAbsolute(g.latest.windowEnd)}, ${g.off} of the ${plural(g.rows.length, 'window')} of the last 30 days off the band`}>
                  {`${fmtDated(Date.parse(g.latest.windowEnd))}, ${g.off} of ${g.rows.length} off`}
                </span>
              </span>
            ),
          }))}
        />
      )}
    </Card>
  );
}

// A term's end, a used reset and a plan change fall inside a week, so their line names their own instant rather than
// a reset.
const SOURCE_BADGE = new Map([
  ['claim', 'reset used'],
  ['plan_changed', 'plan changed'],
  ['term_ended', 'term ended'],
]);
const sourceWord = (reset: AllowanceReset): string | null => SOURCE_BADGE.get(reset.source) ?? null;

function AllowanceColumn({ account, costs, holder, week, window: w }: { account: AllowanceAccount; costs: SubscriptionCosts | null; holder: Pick<Account, 'subscription'>; week: WeekPosition; window: AllowanceWindow }) {
  const { counted, drawn, used } = useMemo(() => {
    const kept = newestResets(w);
    return { counted: kept.counted, drawn: drawnRows(kept.rows), used: kept.used };
  }, [w]);
  const [latest, ...before] = drawn;
  const total = useMemo(() => weeksFigure(w, account, costs, week), [account, costs, w, week]);
  const figure = (reset: AllowanceReset | undefined) => allowanceFigure(reset?.shareLeft ?? null, w.window, account, costs, week, reset);
  // The figure reads the chosen week, so the hover adds the reset's own share of the account's window under the plan
  // the figure prices at: the reset's pair, named by its word where the router prices no tier for it (a free plan, a
  // usage-based seat), so the hover and the dash name one plan, else by the display name or the pair's tier.
  const hover = (reset: AllowanceReset) => {
    const pair = pairOf(account, reset);
    const plan = pair.plan === 'free' || pair.plan === 'usage_based' ? planWordLabel(pair.plan) : hintPlan(holder, pair.tier);
    return plan === null ? resetHover(reset) : `${resetHover(reset)}\n${ownShareHover(plan, w.window, reset.shareLeft)}`;
  };
  const latestWord = latest === undefined ? null : sourceWord(latest);
  return (
    <div className="allowance__col">
      <div className="wbar__head">
        <span className="wbar__label ellipsis">{windowLabelOf(w.window)}</span>
        <AllowanceText className="wbar__pct num" figure={figure(latest)} />
      </div>
      {latest && (
        <div className="wbar__reset allowance__reset" title={hover(latest)}>
          {`${latestWord === null ? 'left at the reset of' : 'left at'} ${resetInstant(drawnInstant(latest))}`}
          {latestWord !== null && <> <Badge tone="neutral">{latestWord}</Badge></>}
        </div>
      )}
      {before.map((r) => {
        const word = sourceWord(r);
        return (
          // A use in a closed week carries that week's reset, so its row and the week's own share one `resetAt`.
          <div key={`${r.source} ${r.resetAt} ${r.observedAt}`} className="allowance__row" title={hover(r)}>
            <span className="allowance__date">
              {fmtDayMonth(drawnInstant(r))}
              {word !== null && <> <Badge tone="neutral">{word}</Badge></>}
            </span>
            <AllowanceText className="num" figure={figure(r)} />
          </div>
        );
      })}
      <div className="allowance__row allowance__total">
        <span>{`Total, ${plural(counted, 'week')}${used === 0 ? '' : ` and ${plural(used, 'used reset')}`}`}</span>
        <AllowanceText className="num" figure={total} />
      </div>
    </div>
  );
}

// Memoized, since the list's poll and the clock re-render the detail, and each render would rebuild the chart's lines
// from the week of samples its props have not changed. So the detail hands it the empty state's words, never the
// account or the clock, and a `reload` that stays one function.
const TrendChart = memo(function TrendChart({ emptyBody, emptyTitle, error, hasFable, history, loading, reload }: { emptyBody: string; emptyTitle: string; error: string | null; hasFable: boolean; history: QuotaHistory[] | null; loading: boolean; reload: () => Promise<void> }) {
  const ink = useChartInk();
  const data = useMemo(() => (history ? joinTrend(history) : []), [history]);
  // The Fable line draws for the history's own samples too, so a row whose windows the route withholds keeps it.
  const fable = hasFable || (history ?? []).some((h) => h.windowId === '7d_fable' && h.samples.length > 0);
  if (!loading && error !== null) return <ErrorState title="Could not load the 7-day trend" body={error} retry={reload} />;
  if (loading || !history) return <Skeleton height={CHART_HEIGHT} />;
  if (data.length === 0) return <EmptyState title={emptyTitle} body={emptyBody} />;
  const series: { color: string; dashed?: boolean; key: 'u5' | 'u7' | 'uf'; name: string; type: 'linear' | 'monotone'; width: number }[] = [
    ...(data.some((p) => p.u5 !== null) ? [{ color: ink.series[0], key: 'u5' as const, name: '5-hour', type: 'linear' as const, width: 1.5 }] : []),
    { color: ink.series[1], key: 'u7', name: '7-day', type: 'monotone', width: 2 },
    ...(fable ? [{ color: ink.series[2], dashed: true, key: 'uf' as const, name: 'Fable 7-day', type: 'monotone' as const, width: 2 }] : []),
  ];
  return (
    <>
      <div role="img" aria-label={`7-day trend: ${series.map((s) => s.name).join(', ')}`}>
        <ResponsiveContainer width="100%" height={CHART_HEIGHT}>
          <LineChart data={data} margin={{ top: 8, right: 12, bottom: 0, left: 0 }}>
            <CartesianGrid vertical={false} stroke={ink.grid} />
            <XAxis dataKey="at" type="number" domain={['dataMin', 'dataMax']} tickFormatter={(v: number) => fmtDayShort(v)} tickLine={false} axisLine={{ stroke: ink.axis }} minTickGap={60} />
            <YAxis {...PCT_AXIS} />
            <Tooltip cursor={{ stroke: ink.axis }} content={timeTip<(typeof data)[number]>((p) => series.map((s) => ({ color: s.color, label: `${s.name} used`, value: p[s.key] === null ? 'no figure' : pct(p[s.key]) })))} />
            {series.map((s) => (
              <Line key={s.key} type={s.type} dataKey={s.key} stroke={s.color} strokeWidth={s.width} strokeDasharray={s.dashed ? '5 4' : undefined} dot={false} isAnimationActive={false} />
            ))}
          </LineChart>
        </ResponsiveContainer>
      </div>
      <Legend items={series.map((s) => ({ color: s.color, dashed: s.dashed, label: `${s.name} window`, shape: 'line' as const }))} />
    </>
  );
});

const ID_HINT = 'Lowercase letters, digits, and dashes, a letter or digit first, 64 at most. It names the account in every log and URL.';
const ID_MALFORMED = 'not an id the router takes';
// The route's rule on an id, mirrored so the common refusal is held here rather than answered after the start.
const ID_SHAPE = /^[a-z0-9][a-z0-9-]{0,63}$/;
const ID_TAKEN = 'taken, customize the id';
const ID_UNNAMED = 'none yet, the label needs a letter or digit';
// The id line reads a state after `Id:`, where the customized field's hint leads with it as a sentence of its own.
const sentence = (fragment: string) => `${upperFirst(fragment)}.`;

function AddAccountDialog({ open, existingIds, onClose, onDone }: { existingIds: ReadonlySet<string>; onClose: () => void; onDone: (done: { kind: 'api_key'; created: Account } | { id: string; kind: 'oauth'; label: string; session: PairingSession }) => void; open: boolean }) {
  const [kind, setKind] = useState<'api_key' | 'oauth'>('oauth');
  const [label, setLabel] = useState('');
  // Null while the id follows the label. A string once customize revealed the input, '' following the label again.
  const [customId, setCustomId] = useState<string | null>(null);
  const [secret, setSecret] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // A reopened dialog starts blank: the id it last created is taken, and the router refuses a second account under it.
  const [wasOpen, setWasOpen] = useState(open);
  if (wasOpen !== open) {
    setWasOpen(open);
    if (open) {
      setKind('oauth');
      setLabel('');
      setCustomId(null);
      setSecret('');
      setError(null);
    }
  }

  const derived = derivedId(label);
  const custom = customId?.trim() ?? '';
  const id = custom || derived.id;
  const unnamed = !custom && derived.unnamed;
  // Held before the route's 409, as the key and pool dialogs hold a taken derived id. The route stays the backstop.
  const taken = !unnamed && existingIds.has(id);
  const malformed = !unnamed && !ID_SHAPE.test(id);
  const unsaved = label.trim() !== '' || (customId ?? '') !== '' || secret !== '';
  const held = !label.trim() || unnamed || taken || malformed || (kind === 'api_key' && !secret);

  // An OAuth account is written by the pairing's confirm. The start runs here rather than in the pairing dialog so a
  // refused start leaves the typed draft in reach, with the route's sentence under it.
  const proceed = async () => {
    setBusy(true);
    setError(null);
    try {
      if (kind === 'oauth') {
        const session = await api.startPairing({ id, label: label.trim() });
        onDone({ id, kind: 'oauth', label: label.trim(), session });
      } else {
        const created = await api.createAccount({ id, kind: 'api_key', label: label.trim(), secret });
        onDone({ kind: 'api_key', created });
      }
    } catch (e) {
      setError(messageOf(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open={open}
      onClose={onClose}
      title="Add account"
      subtitle="Subscription logins share your Claude.ai quota. API keys bill per token against a Console workspace."
      busy={busy}
      unsaved={unsaved}
      footer={
        <>
          <Button variant="ghost" disabled={busy} onClick={onClose}>
            Cancel
          </Button>
          <Button variant="primary" busy={busy} disabled={held} onClick={() => void proceed()}>
            {kind === 'oauth' ? 'Start pairing' : 'Add API key'}
          </Button>
        </>
      }
    >
      {/* The body is a flex column, which would stretch the segmented control across it. */}
      <div className="row">
        <Segmented<'api_key' | 'oauth'>
          ariaLabel="Account type"
          value={kind}
          onChange={setKind}
          options={[
            { value: 'oauth', label: 'OAuth login' },
            { value: 'api_key', label: 'API key' },
          ]}
        />
      </div>
      <Field label="Label" hint="Short name used in pools and logs.">
        <Input value={label} onChange={(e) => setLabel(e.target.value)} placeholder={kind === 'oauth' ? 'home' : 'Office workspace'} />
      </Field>
      {customId === null ? (
        <p className="field__hint">
          <span className="mono">Id: {unnamed ? ID_UNNAMED : id}</span>
          {taken && ` ${ID_TAKEN}`}{' '}
          <button type="button" className="link-btn" onClick={() => setCustomId(unnamed ? '' : id)}>
            customize
          </button>
          <br />
          {ID_HINT}
        </p>
      ) : (
        <Field label="Id" hint={unnamed ? `${sentence(ID_UNNAMED)} ${ID_HINT}` : taken ? `${sentence(ID_TAKEN)} ${ID_HINT}` : malformed ? `${sentence(ID_MALFORMED)} ${ID_HINT}` : ID_HINT}>
          <Input value={customId} onChange={(e) => setCustomId(e.target.value)} placeholder={unnamed ? '' : derived.id} className="mono" aria-invalid={taken || malformed || undefined} />
        </Field>
      )}
      {kind === 'api_key' && (
        <Field label="API key">
          <Input type="password" autoComplete="off" value={secret} onChange={(e) => setSecret(e.target.value)} placeholder="sk-ant-…" className="mono" />
        </Field>
      )}
      {kind === 'oauth' && <p className="secondary">Pairing opens the Claude.ai login in your browser and asks you to paste the address it lands on. The router stores the refresh token encrypted and renews the access token on its own.</p>}
      {error && <Refusal>{error}</Refusal>}
    </Dialog>
  );
}

type PairStep = 1 | 2;

const PAIR_STEPS: { label: string; step: PairStep }[] = [
  { step: 1, label: 'Log in and paste the address' },
  { step: 2, label: 'Confirm' },
];

/**
 * What the dialog opens on: an OAuth row to start a pairing for, or a pairing Add account already started for the row
 * its confirm creates under `id`.
 */
type PairingTarget = { accountId: string } | { id: string; session: PairingSession };

function PairingDialog({ pairing, onClose, onPaired }: { onClose: () => void; onPaired: (p: PairingPreview, confirmed: PairingConfirmed) => void; pairing: { label: string; repair: boolean; start: PairingTarget } | null }) {
  const open = pairing !== null;
  const start = pairing?.start ?? null;
  const [session, setSession] = useState<PairingSession | null>(null);
  const [step, setStep] = useState<PairStep>(1);
  const [callback, setCallback] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [preview, setPreview] = useState<PairingPreview | null>(null);
  // A credential sealed under another storage key refuses every confirm until a disconnect deletes it, so the footer
  // offers Disconnect in Confirm's place.
  const [sealed, setSealed] = useState(false);
  const cancelButton = useRef<HTMLButtonElement>(null);
  // Submit leaves with the focus as its answer lands. The identity takes it, since a second press of Enter that comes
  // just then presses nothing there.
  const handOn = useHandOn();
  const identity = useRef<HTMLDivElement>(null);
  // Confirm leaves with the focus as Disconnect takes its place, so the answer that deletes nothing takes the focus.
  useEffect(() => {
    if (sealed) cancelButton.current?.focus();
  }, [sealed]);
  const now = useNow(1_000, open);
  const restart = (next: PairingSession | null) => {
    setSession(next);
    setStep(1);
    setCallback('');
    setError(null);
    setPreview(null);
    setSealed(false);
  };

  // An opening, or a new start while open, resets the steps in the render that brings it. The page replaces its start
  // only as it opens or closes the dialog, so the start's identity names the opening.
  const [openedFor, setOpenedFor] = useState<PairingTarget | null>(null);
  if (openedFor !== start) {
    setOpenedFor(start);
    if (start !== null) restart('session' in start ? start.session : null);
  }
  // The start effect's run while the dialog stays open. The Disconnect's fresh start reads it, since a move to another
  // view unmounts the dialog while the disconnect is out.
  const live = useRef({ alive: false });
  // The route consumes the session once its claim lands, so the Cancel after a confirm sends nothing, and a session the
  // claim or the transport left standing expires on its own.
  const consumed = useRef<string | null>(null);
  useEffect(() => {
    if (start === null || 'session' in start) return;
    const run = { alive: true };
    live.current = run;
    api.startPairing(start).then(
      (s) => {
        // A pairing that lands after the dialog closed would hold the account until its own deadline.
        if (run.alive) setSession(s);
        else void api.cancelPairing(s.id).catch(() => undefined);
      },
      (e: unknown) => {
        if (run.alive) setError(messageOf(e));
      },
    );
    return () => {
      run.alive = false;
    };
  }, [start]);

  const dismiss = () => {
    // The router keeps the account busy until the pairing expires, so leaving unconfirmed gives the session back.
    if (session && session.id !== consumed.current) void api.cancelPairing(session.id).catch(() => undefined);
    onClose();
  };

  const expired = session ? Date.parse(session.expiresAt) <= now : false;
  const remaining = session ? Math.max(0, Date.parse(session.expiresAt) - now) : 0;

  const submit = async () => {
    if (!session) return;
    setBusy(true);
    setError(null);
    try {
      const pasted = callback.trim();
      // A pasted callback URL carries its own state; a bare code borrows the one this pairing started under.
      const p = await api.completePairing(session.id, /^https?:\/\//i.test(pasted) ? { url: pasted } : { code: pasted, state: session.state });
      handOn(() => identity.current);
      setPreview(p);
      setStep(2);
    } catch (e) {
      setError(messageOf(e));
    } finally {
      setBusy(false);
    }
  };

  const confirm = async () => {
    if (!session || !preview) return;
    setBusy(true);
    setError(null);
    consumed.current = session.id;
    try {
      const confirmed = await api.confirmPairing(session.id);
      onPaired(preview, confirmed);
    } catch (e) {
      setError(messageOf(e));
      if (e instanceof ApiError && e.code === 'sealed_under_another_key') setSealed(true);
    } finally {
      setBusy(false);
    }
  };

  // The router failed this pairing on the sealed answer and cancels the account's pairings on the disconnect, so the
  // way on is a fresh pairing. The sealed answer comes on an existing slot alone, which the page opens by its id.
  const disconnect = async () => {
    if (!(start !== null && 'accountId' in start)) return;
    const { accountId } = start;
    const run = live.current;
    setBusy(true);
    setError(null);
    try {
      await api.disconnectAccount(accountId);
      if (!run.alive) return;
      const s = await api.startPairing({ accountId });
      if (!run.alive) {
        void api.cancelPairing(s.id).catch(() => undefined);
        return;
      }
      restart(s);
    } catch (e) {
      if (run.alive) setError(messageOf(e));
    } finally {
      setBusy(false);
    }
  };

  const title = pairing?.repair ? `Re-pair ${pairing.label}` : `Pair ${pairing?.label || 'new account'}`;
  return (
    <Dialog
      open={open}
      onClose={dismiss}
      title={title}
      width={600}
      busy={busy}
      unsaved={callback.trim() !== '' || preview !== null}
      footer={
        <>
          <Button ref={cancelButton} variant="ghost" disabled={busy} onClick={dismiss}>
            Cancel
          </Button>
          {step === 1 ? (
            <Button variant="primary" busy={busy} disabled={!session || !callback.trim() || expired} onClick={() => void submit()}>
              {busy ? 'Checking…' : 'Submit'}
            </Button>
          ) : sealed ? (
            // Keyed apart: Confirm's node holds the focus, and on it the danger button would take an Enter that comes
            // ahead of the move to Cancel.
            <Button key="disconnect" variant="danger" busy={busy} onClick={() => void disconnect()}>
              Disconnect
            </Button>
          ) : (
            // Keyed apart: Submit's node holds the focus, and on it a second press of Enter that comes as the answer
            // lands would confirm an identity that the operator has not read.
            <Button key="confirm" variant="primary" busy={busy} onClick={() => void confirm()}>
              {busy ? 'Saving…' : 'Confirm'}
            </Button>
          )}
        </>
      }
    >
      <ol className="steps" aria-label="Pairing steps">
        {PAIR_STEPS.map((s) => (
          <li key={s.step} className={s.step === step ? 'is-current' : s.step < step ? 'is-done' : ''} aria-current={s.step === step ? 'step' : undefined}>
            <span className="steps__num">{s.step}</span>
            {s.label}
          </li>
        ))}
      </ol>

      {error && <Refusal>{error}</Refusal>}

      {step === 1 && (
        <div className="stack">
          <p className="secondary">Open the authorization link, sign in to Claude.ai, and approve the router. The browser then lands on a callback address that will not load, since nothing listens on that port. Paste the URL from the address bar, or the code alone.</p>
          {session ? (
            <div className="secret">
              <code className="pairing__url">{session.authorizeUrl}</code>
              <CopyButton text={session.authorizeUrl} label="Copy" />
            </div>
          ) : (
            <Skeleton height={40} />
          )}
          <div className="row">
            <a className="btn btn--secondary btn--md" href={session?.authorizeUrl} target="_blank" rel="noreferrer" aria-disabled={!session}>
              Open in browser
            </a>
            <PairingExpiry remaining={remaining} expired={expired} ready={session !== null} />
          </div>
          <Field label="Paste the URL your browser landed on, or the code">
            {/* Remounted as the session lands so the autofocus runs then: the paste is the dialog's one typed step,
                and there is nothing to paste before the link exists. */}
            <Input key={session ? 'ready' : 'pending'} value={callback} onChange={(e) => setCallback(e.target.value)} placeholder={`${session?.redirectUri ?? 'http://localhost:…/callback'}?code=…&state=…`} className="mono" autoFocus={session !== null} />
          </Field>
          {session && (
            <p className="muted">
              Registered redirect: <code>{session.redirectUri}</code>
            </p>
          )}
        </div>
      )}

      {step === 2 && preview && (
        <div ref={identity} className="stack" role="group" aria-label="Identity" tabIndex={-1}>
          <p className="secondary">Confirm the identity below to store the refresh token for this account.</p>
          <KeyValue
            rows={[
              { label: 'Email', value: preview.email, mono: true },
              { label: 'Organization', value: preview.organization },
            ]}
          />
        </div>
      )}
    </Dialog>
  );
}

function PairingExpiry({ remaining, expired, ready }: { expired: boolean; ready: boolean; remaining: number }) {
  if (!ready) return <span className="muted">Preparing the login link…</span>;
  // The visible line ticks every second under a minute; a screen reader hears the time in whole minutes alone, from the
  // region, so the line is hidden from it rather than read beside a region it disagrees with mid-minute.
  const minutes = Math.ceil(remaining / MINUTE);
  return (
    <>
      {expired ? (
        <span className="pairing__expired">This link has expired. Close the dialog and start again.</span>
      ) : (
        <span className="muted num" aria-hidden="true">
          Link expires in {fmtDuration(remaining)}
        </span>
      )}
      <span className="sr-only" aria-live="polite">
        {expired ? 'This link has expired.' : `Link expires in ${plural(minutes, 'minute')}`}
      </span>
    </>
  );
}
